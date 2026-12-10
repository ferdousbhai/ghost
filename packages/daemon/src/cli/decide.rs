//! `ghost decide`: choose or inspect the decision model (`ghost decide model ...`),
//! and classify one JSON item or a batch against typed `choice`, `bool`, and
//! `score` questions (`POST /api/decide`, CONTRACTS.md "Decision model").
use super::commands::{format_context, latest_versions, provider_for_owner};
use super::common::{read_argument_json, stdin_text};
use super::output::{Rendered, table};
use super::{CliError, Context, EXIT_SUCCESS};
use serde_json::{Map, Value, json};
use std::time::Duration;

/// Chunk size per HTTP `POST /api/decide` call when streaming large batches.
const BATCH_CHUNK: usize = 100;
/// Generous HTTP wait for local decision-model batches.
const DECIDE_TIMEOUT: Duration = Duration::from_secs(300);
/// Cap on stdin read for one CLI invocation (16 MiB).
const MAX_STDIN_BYTES: u64 = 16 * 1_048_576;

/// One sentence describing the configured decision model, matching `commands::answers`.
pub(crate) fn decision_summary(model: &Value, machine: Option<&str>) -> String {
    let place = machine.unwrap_or("this machine");
    match (model["where"].as_str(), model["name"].as_str()) {
        (Some("cloud"), name) => {
            let shown = name.or_else(|| model["chosen"].as_str().filter(|chosen| !chosen.is_empty())).unwrap_or("A cloud decision model");
            format!("{shown} classifies decisions, a cloud model: data sent to `ghost decide` leaves {place}.")
        }
        _ if *model == Value::Bool(false) => {
            format!("No decision model on {place}: start `llama serve`, set up a local model, or run `ghost decide model <provider>/<model>`.")
        }
        (_, name) => {
            let shown = name.or_else(|| model["chosen"].as_str().filter(|chosen| !chosen.is_empty())).unwrap_or("A decision model");
            format!("{shown} classifies decisions, on {place}.")
        }
    }
}

struct ListedClassifier {
    provider: String,
    model: String,
    context: Option<u64>,
    api: String,
    local: bool,
}

fn provider_classifiers(ctx: &mut Context, search: &[String]) -> Result<Vec<ListedClassifier>, CliError> {
    let ran = provider_for_owner(ctx, "classifiers", search)?
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| CliError::failure(format!("Ghost's provider bridge could not be run: {error}")))?;
    if !ran.status.success() {
        return Err(CliError::failure(format!("Could not list decision models: {}", String::from_utf8_lossy(&ran.stderr).trim())));
    }
    let parsed: Value =
        serde_json::from_slice(&ran.stdout).map_err(|error| CliError::failure(format!("Could not read decision model list: {error}")))?;
    let items = parsed["models"].as_array().map(Vec::as_slice).unwrap_or_default();
    Ok(items
        .iter()
        .filter_map(|item| {
            let provider = item["provider"].as_str()?;
            let model = item["model"].as_str()?;
            crate::config::model_choice(&format!("{provider}/{model}"))?.as_ref()?;
            Some(ListedClassifier {
                provider: provider.to_string(),
                model: model.to_string(),
                context: item["context"].as_u64(),
                api: item["api"].as_str().unwrap_or_default().to_string(),
                local: item["local"].as_bool().unwrap_or(false),
            })
        })
        .collect())
}

fn list_decision_models(ctx: &mut Context, search: &[String]) -> Result<i32, CliError> {
    let listed = provider_classifiers(ctx, search)?;
    let pairs: Vec<(String, String)> = listed.iter().map(|entry| (entry.provider.clone(), entry.model.clone())).collect();
    let models: Vec<Value> = listed
        .iter()
        .map(|entry| {
            json!({
                "provider": entry.provider,
                "model": entry.model,
                "local": entry.local,
                "api": entry.api,
                "context": entry.context,
            })
        })
        .collect();
    let latest: Vec<Value> = latest_versions(&pairs).into_iter().map(|(provider, model)| json!({ "provider": provider, "model": model })).collect();
    ctx.emit(&json!({ "models": models, "latest": latest }), || {
        if listed.is_empty() {
            return Rendered::Both {
                human: "No decision models found. Start `llama serve` for local models, or run `ghost model login` to sign in.\n".to_string(),
                quiet: String::new(),
            };
        }
        let rows: Vec<Vec<String>> = listed
            .iter()
            .map(|entry| {
                let kind = if entry.local { if entry.api == "typesafe-system-one" { "local (native)" } else { "local (classify)" } } else { "cloud" };
                vec![entry.provider.clone(), entry.model.clone(), kind.to_string(), format_context(entry.context)]
            })
            .collect();
        let quiet: String = listed.iter().map(|entry| format!("{}/{}\n", entry.provider, entry.model)).collect();
        Rendered::Both { human: format!("{}\n", table(&rows, Some(&["PROVIDER", "MODEL", "WHERE", "CONTEXT"]))), quiet }
    });
    Ok(EXIT_SUCCESS)
}

fn decision_model_subcommand(ctx: &mut Context) -> Result<i32, CliError> {
    for flag in ["batch", "bool", "question", "choice", "score", "true", "false", "spec", "state", "temperature"] {
        if ctx.parsed.boolean(flag) || ctx.parsed.string(flag).is_some() {
            return Err(CliError::usage(format!("--{flag} is not valid with `ghost decide model`.")));
        }
    }
    let rest = &ctx.parsed.positionals[1..];
    if rest.first().map(String::as_str) == Some("list") {
        let search = rest[1..].to_vec();
        return list_decision_models(ctx, &search);
    }
    if rest.len() > 1 {
        return Err(CliError::usage("ghost decide model takes at most one model argument, or `list [search...]`."));
    }
    let chosen = rest.first().cloned();
    let body = match chosen.as_deref() {
        None => json!({ "decisionModel": ctx.request("GET", "/api/ghost", None)?.get("decisionModel").cloned().unwrap_or(Value::Bool(false)) }),
        Some("local") => ctx.request("PUT", "/api/ghost/decision-model", Some(&json!({ "model": "local" })))?,
        Some(said) if crate::config::model_choice(said).is_some_and(|named| named.is_some()) => {
            ctx.request("PUT", "/api/ghost/decision-model", Some(&json!({ "model": said })))?
        }
        Some(other) => {
            return Err(CliError::usage(format!(
                "ghost decide model does not know \"{other}\"; use local, a model as `ghost decide model list` names it (<provider>/<model>), or list."
            )));
        }
    };
    let machine = ctx.client()?.machine().map(str::to_string);
    let sentence = format!("{}\n", decision_summary(&body["decisionModel"], machine.as_deref()));
    ctx.emit(&body, || match chosen {
        Some(_) => Rendered::Secondary(sentence),
        None => Rendered::Both { human: sentence, quiet: format!("{}\n", body["decisionModel"]["where"].as_str().unwrap_or("none")) },
    });
    Ok(EXIT_SUCCESS)
}

/// Convert raw text or JSON into a state value acceptable by every classifier API.
fn parse_state_value(raw: &str) -> Value {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(other) if !other.is_null() => json!({ "value": other }),
        _ => json!({ "text": raw }),
    }
}

/// Parse batch input from stdin: a JSON array of items, or newline-delimited JSON / plain text lines.
fn parse_batch_items(raw: &str) -> Result<Vec<Value>, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage("No items provided on stdin for --batch."));
    }
    if trimmed.starts_with('[')
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed)
    {
        if items.is_empty() {
            return Err(CliError::usage("Input JSON array is empty."));
        }
        return Ok(items
            .into_iter()
            .map(|item| match item {
                Value::Object(map) => Value::Object(map),
                other => json!({ "value": other }),
            })
            .collect());
    }
    let mut items = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        items.push(parse_state_value(line));
    }
    if items.is_empty() {
        return Err(CliError::usage("No items provided on stdin for --batch."));
    }
    Ok(items)
}

fn build_inline_questions(ctx: &Context) -> Result<Option<Map<String, Value>>, CliError> {
    let question = ctx.parsed.string("question");
    let choices = ctx.parsed.strings("choice");
    let scores = ctx.parsed.strings("score");
    let is_bool = ctx.parsed.boolean("bool");
    let true_desc = ctx.parsed.string("true");
    let false_desc = ctx.parsed.string("false");

    let any_shorthand = !choices.is_empty() || !scores.is_empty() || is_bool || true_desc.is_some() || false_desc.is_some();
    let Some(instructions) = question else {
        if any_shorthand {
            return Err(CliError::usage("--choice, --score, and --bool require --question <instructions>."));
        }
        return Ok(None);
    };
    let kinds = usize::from(!choices.is_empty()) + usize::from(!scores.is_empty()) + usize::from(is_bool);
    if kinds == 0 {
        return Err(CliError::usage("--question requires --choice <key=desc> (at least 2), --score <level> (at least 2), or --bool."));
    }
    if kinds > 1 {
        return Err(CliError::usage("Use only one of --choice, --score, or --bool with --question."));
    }
    if !is_bool && (true_desc.is_some() || false_desc.is_some()) {
        return Err(CliError::usage("--true and --false are only valid with --bool."));
    }

    let built = if !choices.is_empty() {
        if choices.len() < 2 {
            return Err(CliError::usage("Provide at least two --choice <key[=description]> flags."));
        }
        let mut criteria = Map::new();
        for entry in choices {
            let (key, desc) = match entry.split_once('=') {
                Some((k, d)) => (k.trim(), d.trim()),
                None => (entry.trim(), ""),
            };
            if key.is_empty() {
                return Err(CliError::usage(format!("Invalid --choice \"{entry}\": key must not be empty.")));
            }
            criteria.insert(key.to_string(), Value::String(desc.to_string()));
        }
        json!({ "type": "choice", "instructions": instructions, "criteria": criteria })
    } else if !scores.is_empty() {
        if scores.len() < 2 {
            return Err(CliError::usage("Provide at least two --score <level> flags."));
        }
        let levels: Vec<Value> = scores.into_iter().map(|s| Value::String(s.to_string())).collect();
        json!({ "type": "score", "instructions": instructions, "criteria": levels })
    } else {
        json!({
            "type": "bool",
            "instructions": instructions,
            "criteria": { "true": true_desc.unwrap_or(""), "false": false_desc.unwrap_or("") }
        })
    };

    let mut map = Map::new();
    map.insert("answer".to_string(), built);
    Ok(Some(map))
}

fn format_answer_short(answer: &Value) -> String {
    match answer["type"].as_str() {
        Some("choice") => answer["choice"].as_str().unwrap_or_default().to_string(),
        Some("bool") => {
            let p = answer["probability"].as_f64().unwrap_or(0.0);
            format!("{p:.3}")
        }
        Some("score") => {
            let s = answer["score"].as_f64().unwrap_or(0.0);
            format!("{s:.2}")
        }
        _ => answer.to_string(),
    }
}

fn format_answer_human(id: &str, answer: &Value) -> String {
    match answer["type"].as_str() {
        Some("choice") => {
            let choice = answer["choice"].as_str().unwrap_or("—");
            let conf = (answer["confidence"].as_f64().unwrap_or(0.0) * 100.0).round();
            format!("{id}: {choice} ({conf:.0}%)")
        }
        Some("bool") => {
            let p = answer["probability"].as_f64().unwrap_or(0.0);
            let verdict = if p >= 0.5 { "yes" } else { "no" };
            format!("{id}: {verdict} ({:.0}%)", p * 100.0)
        }
        Some("score") => {
            let score = answer["score"].as_f64().unwrap_or(0.0);
            let conf = (answer["confidence"].as_f64().unwrap_or(0.0) * 100.0).round();
            format!("{id}: {score:.2} ({conf:.0}%)")
        }
        _ => format!("{id}: {answer}"),
    }
}

fn format_answers_quiet(answers: &Map<String, Value>) -> String {
    if answers.len() == 1 {
        return answers.values().next().map(format_answer_short).unwrap_or_default();
    }
    answers.iter().map(|(id, ans)| format!("{id}={}", format_answer_short(ans))).collect::<Vec<_>>().join("\t")
}

fn post_decide(ctx: &mut Context, body: &Value) -> Result<Value, CliError> {
    // Allow generous timeout for local decision-model batches unless tests tightened ctx.timeout below default.
    let timeout = if ctx.timeout == crate::client::CONTROL_TIMEOUT { DECIDE_TIMEOUT } else { ctx.timeout };
    Ok(ctx.client()?.request("POST", "/api/decide", Some(body), Some(timeout))?)
}

pub fn decide_command(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.first().map(String::as_str) == Some("model") {
        return decision_model_subcommand(ctx);
    }
    if !ctx.parsed.positionals.is_empty() {
        return Err(CliError::usage(format!(
            "ghost decide does not take positional \"{}\"; use `ghost decide model ...`, `--question ...`, `--spec <file>`, or pipe JSON on stdin.",
            ctx.parsed.positionals[0]
        )));
    }

    let temperature = match ctx.parsed.string("temperature") {
        Some(raw) => {
            let n = raw
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n > 0.0)
                .ok_or_else(|| CliError::usage("--temperature must be a positive number."))?;
            Some(n)
        }
        None => None,
    };

    let inline_questions = build_inline_questions(ctx)?;
    let spec_path = ctx.parsed.string("spec").map(str::to_string);
    if inline_questions.is_some() && spec_path.is_some() {
        return Err(CliError::usage("Use either --spec <file> or --question, not both."));
    }
    let batch_flag = ctx.parsed.boolean("batch");
    let state_arg = ctx.parsed.string("state").map(str::to_string);
    if batch_flag && state_arg.is_some() {
        return Err(CliError::usage("Use either --batch (stdin items) or --state <item>, not both."));
    }

    // Read stdin once if needed (never block waiting on an interactive TTY).
    let read_stdin = |ctx: &mut Context| -> Result<Option<String>, CliError> {
        if ctx.runtime.stdin.is_tty {
            return Ok(None);
        }
        let text = stdin_text(&mut ctx.runtime.stdin, Some(MAX_STDIN_BYTES)).map_err(CliError::usage)?;
        Ok((!text.trim().is_empty()).then_some(text))
    };

    // Assemble (questions, optional temperature, single state OR batch items).
    let (questions, spec_temp, single_state, single_images, batch_items) = if let Some(path) = spec_path {
        let spec = read_argument_json(&path)?;
        let obj = spec.as_object().ok_or_else(|| CliError::usage(format!("{path} must contain a JSON object.")))?;
        let questions = obj
            .get("questions")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| CliError::usage(format!("{path} must contain a \"questions\" object.")))?;
        let spec_temp = obj.get("temperature").and_then(Value::as_f64);
        if batch_flag {
            let raw = read_stdin(ctx)?.ok_or_else(|| CliError::usage("--batch reads JSONL or a JSON array from stdin."))?;
            (questions, spec_temp, None, None, Some(parse_batch_items(&raw)?))
        } else if let Some(raw_state) = state_arg {
            (questions, spec_temp, Some(parse_state_value(&raw_state)), None, None)
        } else if let Some(items) = obj.get("items").and_then(Value::as_array) {
            (questions, spec_temp, None, None, Some(items.clone()))
        } else if let Some(state) = obj.get("state") {
            (questions, spec_temp, Some(state.clone()), obj.get("images").cloned(), None)
        } else {
            let raw = read_stdin(ctx)?.ok_or_else(|| CliError::usage("Provide an item on stdin, with --state, or inside the --spec file."))?;
            (questions, spec_temp, Some(parse_state_value(&raw)), None, None)
        }
    } else if let Some(questions) = inline_questions {
        if batch_flag {
            let raw = read_stdin(ctx)?.ok_or_else(|| CliError::usage("--batch reads JSONL or a JSON array from stdin."))?;
            (questions, None, None, None, Some(parse_batch_items(&raw)?))
        } else if let Some(raw_state) = state_arg {
            (questions, None, Some(parse_state_value(&raw_state)), None, None)
        } else {
            let raw = read_stdin(ctx)?.ok_or_else(|| CliError::usage("Provide an item via --state or on stdin."))?;
            (questions, None, Some(parse_state_value(&raw)), None, None)
        }
    } else {
        // Raw JSON request on stdin: `{ state|items, questions, temperature?, images? }`.
        let raw = read_stdin(ctx)?.ok_or_else(|| {
            CliError::usage(
                "Provide --question with --choice/--bool/--score, --spec <file>, a raw JSON request on stdin, or `ghost decide model ...`.",
            )
        })?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|_| CliError::usage("stdin must be a JSON request object with \"questions\" and \"state\" or \"items\"."))?;
        let obj = parsed.as_object().ok_or_else(|| CliError::usage("stdin must be a JSON object."))?;
        let questions = obj
            .get("questions")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| CliError::usage("JSON request on stdin must contain \"questions\"."))?;
        let spec_temp = obj.get("temperature").and_then(Value::as_f64);
        if let Some(items) = obj.get("items").and_then(Value::as_array) {
            (questions, spec_temp, None, None, Some(items.clone()))
        } else if let Some(state) = obj.get("state") {
            (questions, spec_temp, Some(state.clone()), obj.get("images").cloned(), None)
        } else {
            return Err(CliError::usage("JSON request on stdin must contain \"state\" or \"items\"."));
        }
    };

    let effective_temp = temperature.or(spec_temp);

    if let Some(items) = batch_items {
        let mut all_results: Vec<Value> = Vec::with_capacity(items.len());
        let mut total_input = 0u64;
        let mut total_cache_read = 0u64;
        let mut total_cache_write = 0u64;
        let mut total_output = 0u64;
        let mut total_cost = 0.0f64;
        let mut model_name = String::new();
        let mut where_str = String::new();

        for chunk in items.chunks(BATCH_CHUNK) {
            let mut body = Map::new();
            body.insert("items".to_string(), Value::Array(chunk.to_vec()));
            body.insert("questions".to_string(), Value::Object(questions.clone()));
            if let Some(temp) = effective_temp {
                body.insert("temperature".to_string(), json!(temp));
            }
            let reply = post_decide(ctx, &Value::Object(body))?;
            if model_name.is_empty() {
                model_name = reply["model"].as_str().unwrap_or_default().to_string();
                where_str = reply["where"].as_str().unwrap_or_default().to_string();
            }
            if let Some(list) = reply["results"].as_array() {
                all_results.extend(list.iter().cloned());
            }
            total_input += reply["usage"]["input"].as_u64().unwrap_or(0);
            total_cache_read += reply["usage"]["cacheRead"].as_u64().unwrap_or(0);
            total_cache_write += reply["usage"]["cacheWrite"].as_u64().unwrap_or(0);
            total_output += reply["usage"]["output"].as_u64().unwrap_or(0);
            total_cost += reply["usage"]["cost"].as_f64().unwrap_or(0.0);
        }

        let merged = json!({
            "model": model_name,
            "where": where_str,
            "results": all_results,
            "usage": {
                "input": total_input,
                "cacheRead": total_cache_read,
                "cacheWrite": total_cache_write,
                "output": total_output,
                "cost": total_cost,
            }
        });
        ctx.emit(&merged, || {
            let human: String = all_results
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    if entry["ok"] == Value::Bool(true) {
                        format!("{}\n", json!({ "index": index, "ok": true, "answers": entry["answers"] }))
                    } else {
                        format!("{}\n", json!({ "index": index, "ok": false, "error": entry["error"] }))
                    }
                })
                .collect();
            let quiet: String = all_results
                .iter()
                .map(|entry| {
                    if entry["ok"] == Value::Bool(true)
                        && let Some(answers) = entry["answers"].as_object()
                    {
                        format!("{}\n", format_answers_quiet(answers))
                    } else {
                        format!("error: {}\n", entry["error"].as_str().unwrap_or("failed"))
                    }
                })
                .collect();
            Rendered::Both { human, quiet }
        });
        return Ok(EXIT_SUCCESS);
    }

    let state = single_state.ok_or_else(|| CliError::usage("No item provided to decide on."))?;
    let mut body = Map::new();
    body.insert("state".to_string(), state);
    if let Some(images) = single_images {
        body.insert("images".to_string(), images);
    }
    body.insert("questions".to_string(), Value::Object(questions));
    if let Some(temp) = effective_temp {
        body.insert("temperature".to_string(), json!(temp));
    }
    let reply = post_decide(ctx, &Value::Object(body))?;
    ctx.emit(&reply, || {
        let answers = reply["answers"].as_object();
        let human = match answers {
            Some(map) => format!("{}\n", map.iter().map(|(id, ans)| format_answer_human(id, ans)).collect::<Vec<_>>().join("\n")),
            None => format!("{reply}\n"),
        };
        let quiet = match answers {
            Some(map) => format!("{}\n", format_answers_quiet(map)),
            None => String::new(),
        };
        Rendered::Both { human, quiet }
    });
    Ok(EXIT_SUCCESS)
}
