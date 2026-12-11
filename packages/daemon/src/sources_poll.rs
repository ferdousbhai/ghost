//! Periodic snapshot polling for `"sources"` in `config.json` (CONTRACTS.md "For you").
//!
//! Unlike `events` watchers (`inbox.rs`), each polled source runs a read-only CLI command on
//! its configured interval and replaces that source's current snapshot in `ForYou`, so read,
//! archived, or closed items vanish automatically while unchanged items hit the fingerprint
//! cache. Ghost keeps zero app-specific code here: JSON arrays, envelopes, and JSONL outputs
//! are parsed generically by common field names.
use crate::abort::Abort;
use crate::config::SourceConfig;
use crate::env::Env;
use crate::for_you::{
    Candidate, ForYou, OpenTarget, clean_line, command_app_parts, derive_app_open_id, extract_email_addr, extract_https_url, fnv1a_hex,
    valid_https_url, valid_open_arg,
};
use crate::process::{ProcessOptions, run_process};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const MAX_POLL_BYTES: usize = 512 * 1024;
const MAX_POLL_ITEMS: usize = 50;
const MAX_DEPTH: usize = 6;
const POLL_TIMEOUT: Duration = Duration::from_secs(30);
const RELOAD: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(2) };
const MAX_TITLE: usize = 160;
const MAX_FROM: usize = 80;
const MAX_SNIPPET: usize = 200;

const ID_KEYS: &[&str] = &["posting_id", "recording_id", "thread_id", "threadId", "id", "resourceName", "number"];
const CONTAINER_ARRAY_KEYS: &[&str] =
    &["postings", "threads", "items", "events", "notifications", "entries", "results", "records", "topics", "emails"];
const TITLE_KEYS: &[&str] = &["subject", "title", "name", "summary", "displayName", "text", "snippet"];
const FROM_KEYS: &[&str] = &["from", "sender", "creator", "author", "organizer", "repository", "calendar", "chat", "list"];
const SNIPPET_KEYS: &[&str] = &["snippet", "preview", "text", "reason", "body", "description", "summary"];
const AT_KEYS: &[&str] = &[
    "at",
    "last_at",
    "updated_at",
    "updatedAt",
    "date",
    "internalDate",
    "start",
    "starts_at",
    "active_at",
    "created_at",
    "createdAt",
    "updated",
    "created",
];
const OBJECT_WORDS: &[&str] = &["title", "full_name", "nameWithOwner", "name", "displayName", "login", "email", "email_address", "address", "value"];

fn words_of(field: &Value) -> Option<String> {
    match field {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Object(_) => {
            OBJECT_WORDS.iter().find_map(|key| field.get(*key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
        }
        Value::Array(list) => words_of(list.first()?),
        _ => None,
    }
}

fn when_ms(field: &Value) -> Option<i64> {
    let stamp = |n: i64| if n.abs() < 100_000_000_000 { n * 1_000 } else { n };
    match field {
        Value::Number(n) => n.as_i64().map(stamp),
        Value::String(s) if s.len() >= 9 && s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok().map(stamp),
        Value::String(s) => crate::clock::parse_rfc3339(s),
        Value::Object(_) => ["dateTime", "date"].iter().find_map(|k| when_ms(&field[*k])),
        _ => None,
    }
}

/// Extract a `YYYY-MM-DD` date prefix from a `due` or `start` field (strings or `{ dateTime | date }` objects).
fn extract_date(field: &Value) -> Option<String> {
    let raw = match field {
        Value::String(s) => s.trim(),
        Value::Object(_) => ["date", "dateTime"].iter().find_map(|k| field.get(*k).and_then(Value::as_str))?.trim(),
        _ => return None,
    };
    let prefix = raw.get(..10)?;
    if prefix.as_bytes()[4] == b'-' && prefix.as_bytes()[7] == b'-' && prefix.bytes().enumerate().all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        Some(prefix.to_string())
    } else {
        None
    }
}

fn headers(value: &Value, depth: usize) -> Option<&Vec<Value>> {
    match value {
        _ if depth > 4 => None,
        Value::Object(fields) => fields
            .get("headers")
            .and_then(Value::as_array)
            .filter(|list| list.iter().any(|h| h["name"].is_string() && h["value"].is_string()))
            .or_else(|| fields.values().find_map(|f| headers(f, depth + 1))),
        Value::Array(list) => headers(list.first()?, depth + 1),
        _ => None,
    }
}

fn latest_message_field<'a>(object: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let msgs = object.get("messages").and_then(Value::as_array)?;
    let msg = msgs.last()?;
    keys.iter().find_map(|k| msg.get(*k).filter(|v| !v.is_null()))
}

fn has_container_array(value: &Value) -> bool {
    value.as_object().is_some_and(|map| CONTAINER_ARRAY_KEYS.iter().any(|key| map.get(*key).is_some_and(Value::is_array)))
}

fn email_of(field: &Value) -> Option<String> {
    match field {
        Value::String(s) => extract_email_addr(s),
        Value::Object(_) => {
            ["address", "email", "email_address"].iter().find_map(|k| field.get(*k).and_then(Value::as_str).and_then(extract_email_addr))
        }
        Value::Array(list) => email_of(list.first()?),
        _ => None,
    }
}

struct ExtractCtx<'a> {
    source: &'a str,
    app: Option<&'a str>,
    subcommand: Option<&'a str>,
    open_url: Option<&'a str>,
    now_ms: i64,
}

fn expand_open_url(template: &str, raw_id: Option<&str>) -> Option<String> {
    let url = if template.contains("{id}") {
        let id = raw_id?;
        if !valid_open_arg(id) || id.contains("..") || id.chars().any(|c| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '&')) {
            return None;
        }
        template.replace("{id}", id)
    } else {
        template.to_string()
    };
    valid_https_url(&url).then_some(url)
}

fn candidate_from_object(object: &Value, ctx: &ExtractCtx<'_>) -> Option<(Candidate, bool)> {
    let map = object.as_object()?;
    if map.get("event").is_some_and(|v| v == "error")
        || map.get("from_me") == Some(&Value::Bool(true))
        || map.get("done") == Some(&Value::Bool(true))
        || map.get("ok") == Some(&Value::Bool(false))
    {
        return None;
    }
    let hdrs = headers(object, 0);
    let header =
        |name: &str| hdrs?.iter().find(|h| h["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name))).and_then(|h| words_of(&h["value"]));
    let title = TITLE_KEYS
        .iter()
        .find_map(|k| object.get(*k).and_then(words_of))
        .or_else(|| latest_message_field(object, &["subject", "title"]).and_then(words_of))
        .or_else(|| header("subject"))
        .map(|t| clean_line(&t, MAX_TITLE))
        .filter(|t| !t.is_empty())?;
    let from = FROM_KEYS
        .iter()
        .find_map(|k| object.get(*k).and_then(words_of))
        .or_else(|| latest_message_field(object, &["sender", "from"]).and_then(words_of))
        .or_else(|| header("from"))
        .map(|f| clean_line(&f, MAX_FROM))
        .unwrap_or_default();
    let from_address = FROM_KEYS
        .iter()
        .find_map(|k| object.get(*k).and_then(email_of))
        .or_else(|| latest_message_field(object, &["sender", "from"]).and_then(email_of))
        .or_else(|| extract_email_addr(&from));
    let snippet = SNIPPET_KEYS
        .iter()
        .filter_map(|k| object.get(*k).and_then(words_of))
        .chain(latest_message_field(object, &["snippet", "preview", "text"]).and_then(words_of))
        .map(|s| clean_line(&s, MAX_SNIPPET))
        .find(|s| !s.is_empty() && *s != title)
        .unwrap_or_default();
    let due = ["due", "start", "starts_at"].iter().find_map(|k| object.get(*k).and_then(extract_date));
    let at = AT_KEYS
        .iter()
        .find_map(|k| object.get(*k).and_then(when_ms))
        .or_else(|| latest_message_field(object, &["date", "at", "internalDate"]).and_then(when_ms))
        .or_else(|| header("date").and_then(|d| crate::clock::parse_rfc3339(&d)))
        .filter(|t| *t > 0);
    let raw_id = ID_KEYS.iter().find_map(|k| match object.get(*k) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    });
    let url = extract_https_url(object);
    let has_detail = !from.is_empty() || !snippet.is_empty() || at.is_some() || due.is_some() || url.is_some();
    let item_key = raw_id
        .clone()
        .or_else(|| url.as_ref().map(|u| fnv1a_hex(&[ctx.source, u])[..12].to_string()))
        .unwrap_or_else(|| fnv1a_hex(&[ctx.source, &title, &from])[..12].to_string());
    let clean_key = clean_line(&item_key, 120);
    let id = format!("source:{}:{clean_key}", ctx.source);
    let open = ctx
        .app
        .and_then(|a| {
            raw_id
                .as_deref()
                .and_then(|rid| derive_app_open_id(a, ctx.subcommand, rid, object))
                .map(|oid| OpenTarget::App { app: a.to_string(), id: oid })
        })
        .or_else(|| url.map(OpenTarget::Url))
        .or_else(|| ctx.open_url.and_then(|tpl| expand_open_url(tpl, raw_id.as_deref())).map(OpenTarget::Url));
    let due_str = due.as_deref().unwrap_or("");
    let fp = fnv1a_hex(&["source", ctx.source, &clean_key, &title, &from, &snippet, due_str]);
    let cand = Candidate {
        id,
        kind: "source".to_string(),
        source: ctx.source.to_string(),
        title,
        from,
        from_address,
        raw_id,
        snippet,
        due,
        at: at.unwrap_or(ctx.now_ms),
        fingerprint: fp,
        open,
    };
    Some((cand, has_detail))
}

fn collect_value(value: &Value, ctx: &ExtractCtx<'_>, depth: usize, seen: &mut HashSet<String>, out: &mut Vec<Candidate>) {
    if depth > MAX_DEPTH || out.len() >= MAX_POLL_ITEMS {
        return;
    }
    match value {
        Value::Array(list) => {
            for entry in list {
                collect_value(entry, ctx, depth + 1, seen, out);
            }
        }
        Value::Object(fields) => {
            // Unwrap CLI response envelopes (`{ ok, data: { ... } }`, `{ data: [...] }`) before parsing.
            if let Some(data) =
                fields.get("data").filter(|v| v.is_array() || (v.is_object() && (fields.contains_key("ok") || has_container_array(v))))
            {
                collect_value(data, ctx, depth + 1, seen, out);
                return;
            }
            // Descend into named collection arrays (`postings`, `threads`, `items`, `events`, etc.) without turning the wrapper into a fake item.
            let containers: Vec<&Value> = CONTAINER_ARRAY_KEYS.iter().filter_map(|key| fields.get(*key).filter(|v| v.is_array())).collect();
            if !containers.is_empty() {
                for child in containers {
                    collect_value(child, ctx, depth + 1, seen, out);
                }
                return;
            }
            // Skip empty calendar/feed metadata headers (e.g. Google Calendar omits `items` when 0 events match).
            if fields.contains_key("defaultReminders") && fields.contains_key("accessRole") {
                return;
            }
            let parsed = candidate_from_object(value, ctx);
            if let Some((cand, true)) = parsed {
                if seen.insert(cand.id.clone()) {
                    out.push(cand);
                }
                return;
            }
            let before = out.len();
            for child in fields.values().filter(|v| parsed.is_none() || v.is_array()) {
                collect_value(child, ctx, depth + 1, seen, out);
            }
            if out.len() == before
                && let Some((cand, _)) = parsed
                && seen.insert(cand.id.clone())
            {
                out.push(cand);
            }
        }
        _ => {}
    }
}

/// Parse stdout of a polled source command into generic `Candidate`s.
pub fn extract_polled_items(
    source: &str,
    command: &[String],
    app_override: Option<&str>,
    open_url: Option<&str>,
    stdout: &str,
    now_ms: i64,
) -> Vec<Candidate> {
    let starts = std::iter::once(0).chain(stdout.match_indices('\n').map(|(at, _)| at + 1));
    let Some(json_text) = starts.map(|at| &stdout[at..]).find(|rest| rest.starts_with(['{', '['])) else {
        return Vec::new();
    };
    let bounded = if json_text.len() > MAX_POLL_BYTES { &json_text[..MAX_POLL_BYTES] } else { json_text };
    let (app, subcommand) = command_app_parts(command, app_override);
    let ctx = ExtractCtx { source, app: app.as_deref(), subcommand: subcommand.as_deref(), open_url, now_ms };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for value in serde_json::Deserializer::from_str(bounded).into_iter::<Value>().map_while(Result::ok).take(MAX_POLL_ITEMS * 2) {
        collect_value(&value, &ctx, 0, &mut seen, &mut out);
        if out.len() >= MAX_POLL_ITEMS {
            break;
        }
    }
    out
}

/// Dependencies for the background source pollers.
#[derive(Clone)]
pub struct Pollers {
    pub for_you: Arc<ForYou>,
    pub env: Env,
    pub home: PathBuf,
    pub changed: Arc<dyn Fn() + Send + Sync>,
    pub logger: crate::log::Logger,
}

/// Watch `config.json` for `"sources"` and run each source's periodic snapshot command until `stop`.
pub fn watch(pollers: Pollers, config: PathBuf, stop: Abort) {
    std::thread::spawn(move || {
        let mut running: BTreeMap<String, (SourceConfig, Abort, crate::abort::AbortGuard)> = BTreeMap::new();
        let mut seen = None;
        while !stop.is_aborted() {
            let stamp = std::fs::metadata(&config).ok().map(|meta| (meta.ino(), meta.modified().ok(), meta.len()));
            if seen.as_ref() != Some(&stamp) {
                seen = Some(stamp);
                match crate::config::read_sources(&config) {
                    Ok(sources) => {
                        let mut removed = Vec::new();
                        running.retain(|name, (spec, one, _)| {
                            let kept = sources.get(name) == Some(spec);
                            if !kept {
                                one.abort();
                                if !sources.contains_key(name) {
                                    removed.push(name.clone());
                                }
                            }
                            kept
                        });
                        let mut dropped_any = false;
                        for name in removed {
                            dropped_any |= pollers.for_you.remove_source(&name);
                        }
                        if dropped_any {
                            (pollers.changed)();
                        }
                        for (name, spec) in sources {
                            if let std::collections::btree_map::Entry::Vacant(free) = running.entry(name) {
                                let (one, guard) = stop.child();
                                run_poller(&pollers, free.key().clone(), spec.clone(), one.clone());
                                free.insert((spec, one, guard));
                            }
                        }
                        pollers.logger.info("polling sources", json!({ "sources": running.keys().collect::<Vec<_>>() }));
                    }
                    Err(error) => pollers.logger.error("sources are invalid; the pollers run as they were", json!({ "error": error })),
                }
            }
            stop.wait(RELOAD);
        }
    });
}

fn run_poller(pollers: &Pollers, source: String, spec: SourceConfig, stop: Abort) {
    let Pollers { for_you, env, home, changed, logger } = pollers.clone();
    std::thread::spawn(move || {
        while !stop.is_aborted() {
            let argv: Vec<&str> = spec.command.iter().map(String::as_str).collect();
            let mut stdout = String::new();
            let outcome = run_process(
                ProcessOptions {
                    argv: &argv,
                    cwd: &home,
                    env: &env,
                    abort: &stop,
                    timeout: Some(POLL_TIMEOUT),
                    stdin: None,
                    merge_stderr: false,
                    tick: false,
                },
                |chunk| {
                    if stdout.len() < MAX_POLL_BYTES {
                        let left = MAX_POLL_BYTES - stdout.len();
                        let take = chunk.len().min(left);
                        // Keep UTF-8 boundary when capping.
                        let mut end = take;
                        while end > 0 && !chunk.is_char_boundary(end) {
                            end -= 1;
                        }
                        stdout.push_str(&chunk[..end]);
                    }
                },
            );
            if stop.is_aborted() {
                break;
            }
            if outcome.code == Some(0) && outcome.signal.is_none() && outcome.spawn_error.is_none() && !outcome.timed_out {
                let items =
                    extract_polled_items(&source, &spec.command, spec.app.as_deref(), spec.open_url.as_deref(), &stdout, crate::clock::now_ms());
                if for_you.replace_source(&source, items) {
                    changed();
                }
            } else {
                logger.warn(
                    "source poll failed; keeping previous snapshot",
                    json!({ "source": source, "exitCode": outcome.code, "timedOut": outcome.timed_out }),
                );
            }
            stop.wait(spec.every);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-sources-poll-{}", crate::random::uuid()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn extracts_github_gmail_hey_cloudmail_and_icloud_shapes_generically() {
        let now = 1_765_000_000_000;

        // GitHub notifications (`gh api notifications?participating=true`): nested subject.title, repository.full_name, html_url.
        let gh = json!([{
            "id": "99",
            "reason": "review_requested",
            "updated_at": "2026-12-11T08:00:00Z",
            "subject": { "title": "Fix OAuth refresh", "url": "https://api.github.com/repos/ferdousbhai/ghost/pulls/42" },
            "repository": { "full_name": "ferdousbhai/ghost", "html_url": "https://github.com/ferdousbhai/ghost" }
        }])
        .to_string();
        let gh_cmd: Vec<String> = ["gh", "api", "notifications?participating=true"].map(str::to_string).to_vec();
        let gh_items = extract_polled_items("github", &gh_cmd, None, None, &gh, now);
        assert_eq!(gh_items.len(), 1);
        assert_eq!(gh_items[0].title, "Fix OAuth refresh");
        assert_eq!(gh_items[0].from, "ferdousbhai/ghost");
        assert_eq!(gh_items[0].snippet, "review_requested");
        assert_eq!(gh_items[0].open, Some(OpenTarget::Url("https://github.com/ferdousbhai/ghost".into())));

        // Gmail (`gwscli gmail search_threads`): `threads` envelope, `viewUrl`, `messages[0].sender`.
        let gmail = json!({
            "threads": [{
                "id": "th_1",
                "viewUrl": "https://mail.google.com/mail/u/0/#inbox/th_1",
                "subject": "Quarterly invoice",
                "snippet": "Please confirm amount",
                "messages": [{ "sender": "Alice <alice@example.com>", "date": "2026-12-11T07:30:00Z" }]
            }]
        })
        .to_string();
        let gmail_cmd: Vec<String> = ["gwscli", "gmail", "search_threads"].map(str::to_string).to_vec();
        let gmail_items = extract_polled_items("gmail", &gmail_cmd, None, None, &gmail, now);
        assert_eq!(gmail_items.len(), 1);
        assert_eq!(gmail_items[0].title, "Quarterly invoice");
        assert_eq!(gmail_items[0].from, "Alice <alice@example.com>");
        assert_eq!(gmail_items[0].open, Some(OpenTarget::Url("https://mail.google.com/mail/u/0/#inbox/th_1".into())));

        // HEY (`hey box view imbox --json`): `{ data: [...] }`, `app_url`, `creator`.
        let hey = json!({
            "data": [{
                "id": 71,
                "subject": "Boat charter",
                "summary": "Can we depart Saturday?",
                "creator": { "name": "Sam", "email_address": "sam@example.com" },
                "app_url": "https://app.hey.com/topics/71",
                "updated_at": "2026-12-11T06:00:00Z"
            }]
        })
        .to_string();
        let hey_cmd: Vec<String> = ["hey", "box", "view", "imbox", "--json"].map(str::to_string).to_vec();
        let hey_items = extract_polled_items("hey", &hey_cmd, None, None, &hey, now);
        assert_eq!(hey_items.len(), 1);
        assert_eq!(hey_items[0].from, "Sam");
        assert_eq!(hey_items[0].open, Some(OpenTarget::Url("https://app.hey.com/topics/71".into())));

        // Cloudmail (`cloudmail inbox --unread --json`): native app opener `cloudmail open t_1`.
        let cm = json!({
            "ok": true,
            "data": [{ "id": "t_1", "subject": "Domain renewal", "snippet": "Expires soon", "from": { "name": "Registrar" }, "last_at": 1_765_000_000_000_i64 }]
        })
        .to_string();
        let cm_cmd: Vec<String> = ["cloudmail", "inbox", "--unread", "--json"].map(str::to_string).to_vec();
        let cm_items = extract_polled_items("mail", &cm_cmd, None, None, &cm, now);
        assert_eq!(cm_items.len(), 1);
        assert_eq!(cm_items[0].open, Some(OpenTarget::App { app: "cloudmail".into(), id: "t_1".into() }));

        // iCloud Calendar (`icloud calendar list --range today --quiet`): `icloud open calendar:<id>` + due date.
        let cal = json!([
            { "id": "home/ev1", "title": "Dentist", "calendar": "Personal", "start": "2026-12-11T14:00:00Z" },
            { "id": "home/ev2", "title": "Already finished", "done": true, "start": "2026-12-11T08:00:00Z" }
        ])
        .to_string();
        let cal_cmd: Vec<String> = ["icloud", "calendar", "list", "--range", "today", "--quiet"].map(str::to_string).to_vec();
        let cal_items = extract_polled_items("icloud-cal", &cal_cmd, None, None, &cal, now);
        assert_eq!(cal_items.len(), 1);
        assert_eq!(cal_items[0].due.as_deref(), Some("2026-12-11"));
        assert_eq!(cal_items[0].open, Some(OpenTarget::App { app: "icloud".into(), id: "calendar:home/ev1".into() }));

        // Real `hey box view imbox --json` nested envelope (`{ ok, data: { name, app_url, postings: [...] }, summary, breadcrumbs }`).
        let hey_real = json!({
            "ok": true,
            "summary": "Imbox — 1 posting",
            "breadcrumbs": [{ "action": "view", "command": "hey box view imbox", "description": "View box" }],
            "data": {
                "id": 1,
                "name": "Imbox",
                "app_url": "https://app.hey.com/boxes/1",
                "postings": [{
                    "id": 987,
                    "name": "Contract revision",
                    "summary": "Attached v2 for signature",
                    "creator": { "name": "Dana", "email_address": "dana@example.com" },
                    "active_at": "2026-12-11T09:00:00Z",
                    "app_url": "https://app.hey.com/topics/987"
                }]
            }
        })
        .to_string();
        let hey_real_items = extract_polled_items("hey", &hey_cmd, None, None, &hey_real, now);
        assert_eq!(hey_real_items.len(), 1);
        assert_eq!(hey_real_items[0].raw_id.as_deref(), Some("987"));
        assert_eq!(hey_real_items[0].title, "Contract revision");
        assert_eq!(hey_real_items[0].from_address.as_deref(), Some("dana@example.com"));
        assert_eq!(hey_real_items[0].open, Some(OpenTarget::Url("https://app.hey.com/topics/987".into())));

        // Real `gwscli gmail search_threads` (subject + sender live inside `messages[]`, thread id at top level).
        let gmail_real = json!({
            "threads": [{
                "id": "19abc",
                "messageCount": 2,
                "messages": [
                    { "id": "19abc", "subject": "Old", "sender": "A <a@example.com>", "threadId": "19abc" },
                    { "id": "19def", "subject": "Re: Budget", "sender": "Bob <bob@example.com>", "threadId": "19abc" }
                ]
            }],
            "resultCountEstimate": "1"
        })
        .to_string();
        let gmail_real_items =
            extract_polled_items("gmail", &gmail_cmd, None, Some("https://mail.google.com/mail/u/0/#inbox/{id}"), &gmail_real, now);
        assert_eq!(gmail_real_items.len(), 1);
        assert_eq!(gmail_real_items[0].raw_id.as_deref(), Some("19abc"));
        assert_eq!(gmail_real_items[0].title, "Re: Budget");
        assert_eq!(gmail_real_items[0].from_address.as_deref(), Some("bob@example.com"));
        assert_eq!(gmail_real_items[0].open, Some(OpenTarget::Url("https://mail.google.com/mail/u/0/#inbox/19abc".into())));

        // Unsafe ids with path traversal or query injection are refused for openUrl templates.
        let bad_id = json!({ "threads": [{ "id": "19abc/../../evil", "subject": "Bad", "from": "a@b.com" }] }).to_string();
        let bad_items = extract_polled_items("gmail", &gmail_cmd, None, Some("https://mail.google.com/mail/u/0/#inbox/{id}"), &bad_id, now);
        assert_eq!(bad_items[0].open, None);

        // Empty Google Calendar response (`defaultReminders` + `accessRole` with no `items`) produces 0 candidates.
        let gcal_empty = json!({
            "summary": "owner@example.com",
            "updated": "2026-12-11T02:00:00.000Z",
            "timeZone": "Asia/Makassar",
            "accessRole": "owner",
            "defaultReminders": [{ "method": "popup", "minutes": 30 }]
        })
        .to_string();
        let gcal_cmd: Vec<String> = ["gwscli", "calendar", "list_events"].map(str::to_string).to_vec();
        assert!(extract_polled_items("gcal", &gcal_cmd, None, None, &gcal_empty, now).is_empty());
    }

    #[test]
    fn hot_reloads_sources_replaces_snapshots_and_removes_dropped_sources() {
        let scratch = Scratch::new();
        let for_you = Arc::new(ForYou::open(crate::for_you::path(&scratch.0)));
        let script = scratch.0.join("poll.sh");
        let payload = scratch.0.join("payload.json");
        std::fs::write(
            &payload,
            json!([{ "id": "1", "title": "PR #12 needs review", "from": "octo", "html_url": "https://github.com/a/b/pull/12" }]).to_string(),
        )
        .unwrap();
        std::fs::write(&script, format!("#!/bin/sh\ncat '{}'\n", payload.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let config = scratch.0.join("config.json");
        std::fs::write(&config, json!({}).to_string()).unwrap();
        let stop = Abort::new();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_cb = hits.clone();
        let pollers = Pollers {
            for_you: for_you.clone(),
            env: Env::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]),
            home: scratch.0.clone(),
            changed: Arc::new(move || {
                hits_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            logger: crate::log::Logger::silent(),
        };
        watch(pollers, config.clone(), stop.clone());

        let until = |pred: &dyn Fn() -> bool| (0..60).any(|_| pred() || (std::thread::sleep(Duration::from_millis(50)), false).1);

        // Adding a source polls immediately without restarting the daemon.
        std::fs::write(&config, json!({ "sources": { "github": { "command": [script.to_string_lossy()], "every": "5m" } } }).to_string()).unwrap();
        assert!(until(&|| for_you.polled().iter().any(|c| c.title == "PR #12 needs review")));
        assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);

        // Removing the source clears its snapshot immediately.
        std::fs::write(&config, json!({}).to_string()).unwrap();
        assert!(until(&|| for_you.polled().is_empty()));

        stop.abort();
    }
}
