//! Bounded in-memory capture for phone web client errors (`POST /api/client-errors` -> `GET /api/status`).
//! Deduplicates by `(kind, message, frame)`, rate-limits to 60 reports/min, retains the 20 newest
//! unique entries, redacts secrets, and logs each newly seen unique key once to stderr/journald.
use crate::clock;
use crate::error::{GhostError, Result};
use crate::log::{Logger, redact_str};
use crate::text;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MAX_ERRORS_PER_REQUEST: usize = 20;
pub const MAX_REPORTS_PER_MINUTE: usize = 60;
pub const MAX_STORED_ERRORS: usize = 20;
const MAX_KIND_CHARS: usize = 64;
const MAX_MESSAGE_CHARS: usize = 2_000;
const MAX_FRAME_CHARS: usize = 300;
const MAX_STACK_CHARS: usize = 4_000;
const MAX_COUNT_PER_ITEM: u32 = 10_000;
const RATE_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientErrorInput {
    pub kind: String,
    pub message: String,
    pub frame: String,
    pub stack: Option<String>,
    pub count: u32,
}

#[derive(Clone, Debug)]
struct StoredError {
    kind: String,
    message: String,
    frame: String,
    count: u64,
    last_seen: String,
}

#[derive(Default)]
struct StoreInner {
    recent_reports: VecDeque<Instant>,
    entries: Vec<StoredError>,
}

/// Thread-safe bounded ring of deduplicated web client errors with a 60/min sliding rate limit.
#[derive(Default)]
pub struct ClientErrorStore {
    inner: Mutex<StoreInner>,
}

fn clean_single_line(raw: &str, max_chars: usize) -> String {
    let sanitized: String = raw.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let redacted = redact_str(sanitized.trim());
    text::prefix(&redacted, max_chars).to_string()
}

fn clean_multiline(raw: &str, max_chars: usize) -> String {
    let sanitized: String =
        raw.chars().filter(|&c| c != '\0' && c != '\r').map(|c| if c.is_control() && c != '\n' && c != '\t' { ' ' } else { c }).collect();
    let redacted = redact_str(&sanitized);
    text::prefix(&redacted, max_chars).to_string()
}

fn optional_string<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(GhostError::invalid(format!("\"{key}\" must be a string."))),
    }
}

/// Parse and bound a `POST /api/client-errors` JSON object (`{ "errors": [...] }`).
pub fn parse_batch(body: &Map<String, Value>) -> Result<Vec<ClientErrorInput>> {
    let items = body.get("errors").and_then(Value::as_array).ok_or_else(|| GhostError::invalid("\"errors\" must be an array."))?;
    let mut parsed = Vec::with_capacity(items.len().min(MAX_ERRORS_PER_REQUEST));
    for raw in items.iter().take(MAX_ERRORS_PER_REQUEST) {
        let obj = raw.as_object().ok_or_else(|| GhostError::invalid("Each entry in \"errors\" must be a JSON object."))?;
        let raw_kind = obj.get("kind").and_then(Value::as_str).ok_or_else(|| GhostError::invalid("\"kind\" must be a non-empty string."))?;
        let kind = clean_single_line(raw_kind, MAX_KIND_CHARS);
        if kind.is_empty() {
            return Err(GhostError::invalid("\"kind\" must be a non-empty string."));
        }
        let raw_message = obj.get("message").and_then(Value::as_str).ok_or_else(|| GhostError::invalid("\"message\" must be a string."))?;
        let message = clean_multiline(raw_message, MAX_MESSAGE_CHARS);
        let frame = optional_string(obj, "frame")?.map(|s| clean_single_line(s, MAX_FRAME_CHARS)).unwrap_or_default();
        let stack = optional_string(obj, "stack")?.map(|s| clean_multiline(s, MAX_STACK_CHARS)).filter(|s| !s.is_empty());
        let count = match obj.get("count") {
            None | Some(Value::Null) => 1,
            Some(Value::Number(n)) => {
                let raw = n.as_u64().ok_or_else(|| GhostError::invalid("\"count\" must be a non-negative integer."))?;
                u32::try_from(raw).unwrap_or(MAX_COUNT_PER_ITEM).clamp(1, MAX_COUNT_PER_ITEM)
            }
            Some(_) => return Err(GhostError::invalid("\"count\" must be a non-negative integer.")),
        };
        parsed.push(ClientErrorInput { kind, message, frame, stack, count });
    }
    Ok(parsed)
}

impl ClientErrorStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a parsed batch subject to the 60 reports/min sliding window, logging each newly seen
    /// unique `(kind, message, frame)` key once. Returns how many items were accepted.
    pub fn record(&self, batch: Vec<ClientErrorInput>, logger: &Logger) -> usize {
        self.record_at(batch, Instant::now(), clock::now_iso(), logger)
    }

    fn record_at(&self, batch: Vec<ClientErrorInput>, now: Instant, now_iso: String, logger: &Logger) -> usize {
        let mut newly_seen: Vec<(String, String, String, u64)> = Vec::new();
        let accepted = {
            let mut inner = self.inner.lock().unwrap();
            while inner.recent_reports.front().is_some_and(|&at| now.saturating_duration_since(at) >= RATE_WINDOW) {
                inner.recent_reports.pop_front();
            }
            let budget = MAX_REPORTS_PER_MINUTE.saturating_sub(inner.recent_reports.len());
            let take = batch.len().min(MAX_ERRORS_PER_REQUEST).min(budget);
            for item in batch.into_iter().take(take) {
                inner.recent_reports.push_back(now);
                let delta = u64::from(item.count);
                if let Some(pos) = inner.entries.iter().position(|e| e.kind == item.kind && e.message == item.message && e.frame == item.frame) {
                    let mut existing = inner.entries.remove(pos);
                    existing.count = existing.count.saturating_add(delta);
                    existing.last_seen = now_iso.clone();
                    inner.entries.push(existing);
                } else {
                    newly_seen.push((item.kind.clone(), clean_single_line(&item.message, 500), item.frame.clone(), delta));
                    inner.entries.push(StoredError {
                        kind: item.kind,
                        message: item.message,
                        frame: item.frame,
                        count: delta,
                        last_seen: now_iso.clone(),
                    });
                    if inner.entries.len() > MAX_STORED_ERRORS {
                        inner.entries.remove(0);
                    }
                }
            }
            take
        };
        for (kind, message, frame, count) in newly_seen {
            logger.warn("web client error", json!({ "kind": kind, "message": message, "frame": frame, "count": count }));
        }
        accepted
    }

    /// Snapshot for `GET /api/status` (`"clientErrors"`), newest entry first.
    pub fn snapshot_json(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        let recent: Vec<Value> = inner
            .entries
            .iter()
            .rev()
            .map(|e| {
                json!({
                    "kind": e.kind,
                    "message": e.message,
                    "frame": e.frame,
                    "count": e.count,
                    "lastSeen": e.last_seen,
                })
            })
            .collect();
        json!({
            "count": inner.entries.len(),
            "recent": recent,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bounds_truncates_and_redacts_secrets() {
        let long_msg = format!("Bearer secret-token-123 {}", "a".repeat(2_500));
        let long_frame = format!("https://summonghost.com/js/app.js:{} ", "9".repeat(400));
        let long_stack = format!("Error: sk-live1234567890abcdef\n{}", "s".repeat(4_500));
        let mut items = Vec::new();
        for i in 0..25 {
            items.push(json!({
                "kind": "error",
                "message": if i == 0 { long_msg.clone() } else { format!("err {i}") },
                "frame": if i == 0 { Value::String(long_frame.clone()) } else { Value::Null },
                "stack": if i == 0 { Value::String(long_stack.clone()) } else { Value::Null },
                "count": if i == 0 { json!(3) } else { Value::Null },
            }));
        }
        let body = json!({ "errors": items }).as_object().unwrap().clone();
        let batch = parse_batch(&body).unwrap();
        assert_eq!(batch.len(), MAX_ERRORS_PER_REQUEST);
        assert_eq!(text::len(&batch[0].message), MAX_MESSAGE_CHARS);
        assert!(!batch[0].message.contains("secret-token-123"));
        assert!(batch[0].message.contains("Bearer [REDACTED]"));
        assert_eq!(text::len(&batch[0].frame), MAX_FRAME_CHARS);
        let stack = batch[0].stack.as_deref().unwrap();
        assert_eq!(text::len(stack), MAX_STACK_CHARS);
        assert!(!stack.contains("sk-live1234567890abcdef"));
        assert_eq!(batch[0].count, 3);
        assert_eq!(batch[1].frame, "");
        assert_eq!(batch[1].count, 1);

        // Invalid shapes are rejected with 400.
        for bad in [
            json!({}),
            json!({ "errors": "nope" }),
            json!({ "errors": [123] }),
            json!({ "errors": [{ "kind": "", "message": "x" }] }),
            json!({ "errors": [{ "kind": "error", "message": 7 }] }),
            json!({ "errors": [{ "kind": "error", "message": "x", "frame": 1 }] }),
            json!({ "errors": [{ "kind": "error", "message": "x", "count": -1 }] }),
        ] {
            assert_eq!(parse_batch(bad.as_object().unwrap()).unwrap_err().status, 400, "{bad}");
        }
    }

    #[test]
    fn deduplicates_evicts_past_20_logs_once_per_key_and_rate_limits_to_60_per_minute() {
        let store = ClientErrorStore::new();
        let (logger, records) = Logger::recording();
        let t0 = Instant::now();

        let item = |msg: &str, frame: &str, count: u32| ClientErrorInput {
            kind: "error".into(),
            message: msg.into(),
            frame: frame.into(),
            stack: None,
            count,
        };

        // Duplicate key increments count, updates lastSeen, and logs ONLY once.
        assert_eq!(store.record_at(vec![item("boom", "app.js:10", 2)], t0, "2026-12-23T00:00:01.000Z".into(), &logger), 1);
        assert_eq!(store.record_at(vec![item("boom", "app.js:10", 5)], t0 + Duration::from_secs(2), "2026-12-23T00:00:03.000Z".into(), &logger), 1);
        let snap = store.snapshot_json();
        assert_eq!(snap["count"], 1);
        assert_eq!(
            snap["recent"],
            json!([{ "kind": "error", "message": "boom", "frame": "app.js:10", "count": 7, "lastSeen": "2026-12-23T00:00:03.000Z" }])
        );
        assert_eq!(records.lock().unwrap().len(), 1);

        // Fill 25 more unique entries (total 27 reports so far): store keeps only the newest 20.
        let batch1: Vec<_> = (1..=20).map(|i| item(&format!("e{i}"), "f.js:1", 1)).collect();
        assert_eq!(store.record_at(batch1, t0 + Duration::from_secs(3), "2026-12-23T00:00:04.000Z".into(), &logger), 20);
        let batch2: Vec<_> = (21..=25).map(|i| item(&format!("e{i}"), "f.js:1", 1)).collect();
        assert_eq!(store.record_at(batch2, t0 + Duration::from_secs(4), "2026-12-23T00:00:05.000Z".into(), &logger), 5);
        let snap = store.snapshot_json();
        assert_eq!(snap["count"], MAX_STORED_ERRORS);
        assert_eq!(snap["recent"][0]["message"], "e25");
        assert_eq!(snap["recent"][19]["message"], "e6");

        // Consume remaining 33 reports of the 60/min budget (2 + 20 + 5 = 27 used -> 33 left).
        let batch3: Vec<_> = (26..=45).map(|i| item(&format!("e{i}"), "f.js:1", 1)).collect();
        assert_eq!(store.record_at(batch3, t0 + Duration::from_secs(5), "2026-12-23T00:00:06.000Z".into(), &logger), 20);
        let batch4: Vec<_> = (46..=65).map(|i| item(&format!("e{i}"), "f.js:1", 1)).collect();
        assert_eq!(store.record_at(batch4, t0 + Duration::from_secs(6), "2026-12-23T00:00:07.000Z".into(), &logger), 13);
        // Budget is now exhausted within the 60-second window.
        assert_eq!(store.record_at(vec![item("overflow", "f.js:1", 1)], t0 + Duration::from_secs(7), "2026-12-23T00:00:08.000Z".into(), &logger), 0);

        // Once the 60-second window expires, new reports are accepted again.
        assert_eq!(
            store.record_at(vec![item("after-window", "f.js:1", 1)], t0 + Duration::from_secs(67), "2026-12-23T00:01:08.000Z".into(), &logger),
            1
        );
        assert_eq!(store.snapshot_json()["recent"][0]["message"], "after-window");
    }
}
