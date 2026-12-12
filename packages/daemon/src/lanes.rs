//! Decision-routed internal execution lanes for Ghost's one continuous conversation
//! (CONTRACTS.md "The conversation"):
//!
//! - Surfaces stay single-conversation (no thread lists, titles, or manual switching).
//! - Internally, `ghostd` maintains up to `MAX_ROUTABLE_LANES` recent lanes (auto-expiring
//!   after `LANE_IDLE_EXPIRY_MS` idle) and runs up to `MAX_RUNNING_LANES` in parallel.
//! - When a decision model is active, each incoming prompt is classified in one bounded
//!   `choice` call across recent lanes plus `"new"` so unrelated side questions run
//!   immediately in parallel and later follow-ups stay with their matching lane.
use crate::abort::Abort;
use crate::decision::{DecisionItem, DecisionRequest, DecisionResponse};
use crate::text;
use crate::turn::RoutePreference;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Primary lane ID; keeps legacy root `.agy-session` / `.claude-session` / `.codex-session` filenames.
pub const PRIMARY_LANE: &str = "main";
/// Hard cap on simultaneously running lanes (protects subprocess RAM, GPU slots, and API burst limits).
pub const MAX_RUNNING_LANES: usize = 3;
/// Maximum recent lanes (running + idle) kept in the decision router's window.
pub const MAX_ROUTABLE_LANES: usize = 6;
/// Idle lanes older than this drop out of automatic routing (remaining in `.conversation.jsonl`).
pub const LANE_IDLE_EXPIRY_MS: i64 = 4 * 3_600_000;
/// Other lanes updated within this window may contribute a brief `<recent-asides>` breadcrumb.
pub const OTHER_LANE_CONTEXT_MS: i64 = 30 * 60_000;
/// Bounded wall-clock budget for a routing decision call before falling back deterministically.
const ROUTE_TIMEOUT: Duration = Duration::from_millis(2_500);
/// Persisted lane summaries inside `conversation/` (mode 0600, trashed on `ghost new --yes`).
const SIDECAR: &str = ".lanes.json";

const FIRST_USER_MAX: usize = 80;
const LAST_USER_MAX: usize = 160;
const LAST_ASSISTANT_MAX: usize = 240;

pub fn is_primary(lane: &str) -> bool {
    lane.is_empty() || lane == PRIMARY_LANE
}

/// Normalize a caller-supplied lane id (`None` / `""` / `"main"` -> `"main"`).
pub fn normalize_lane(lane: Option<&str>) -> String {
    match lane.map(str::trim) {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => PRIMARY_LANE.to_string(),
    }
}

/// Validate a lane identifier (alphanumeric, `-`, `_`, up to 32 chars, not `"new"` or leading `-`/`.`).
pub fn is_valid_lane_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id != "new"
        && !id.starts_with('-')
        && !id.starts_with('.')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Relative session sidecar path inside `conversation/` for a CLI runtime (`".agy-session"`, etc.).
/// `"main"` uses the legacy root path; side lanes live under `.lanes/<lane><base_name>`.
pub fn session_file(base_name: &str, lane: &str) -> String {
    if is_primary(lane) || !is_valid_lane_id(lane) { base_name.to_string() } else { format!(".lanes/{lane}{base_name}") }
}

/// Strip an explicit leading `? ` aside prefix (mirroring `!` / `!!` for shell commands).
/// Attached images (`![...]`) and plain prose (`???`, `?word`) are never treated as an aside prefix.
pub fn strip_aside_prefix(prompt: &str) -> Option<&str> {
    let trimmed = prompt.trim();
    if trimmed.starts_with("![") {
        return None;
    }
    trimmed.strip_prefix("? ").map(str::trim_start)
}

fn compact_line(raw: &str, max: usize) -> String {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("![")).unwrap_or_else(|| raw.trim());
    let single = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if text::len(&single) > max { format!("{}…", text::prefix(&single, max.saturating_sub(1))) } else { single }
}

/// Persisted summary of one internal conversation lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneRecord {
    pub id: String,
    pub first_user: String,
    pub last_user: String,
    pub last_assistant: String,
    pub updated_at: i64,
    pub last_seen_other_at: i64,
    /// Last decision-routed runtime preference for this lane (`Local` or `Cloud`).
    pub route: Option<RoutePreference>,
}

impl LaneRecord {
    fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_string(), json!(self.id));
        obj.insert("firstUser".to_string(), json!(self.first_user));
        obj.insert("lastUser".to_string(), json!(self.last_user));
        obj.insert("lastAssistant".to_string(), json!(self.last_assistant));
        obj.insert("updatedAt".to_string(), json!(self.updated_at));
        obj.insert("lastSeenOtherAt".to_string(), json!(self.last_seen_other_at));
        if let Some(route) = self.route.and_then(RoutePreference::as_str) {
            obj.insert("route".to_string(), json!(route));
        }
        Value::Object(obj)
    }

    fn from_json(v: &Value) -> Option<Self> {
        let id = v.get("id").and_then(Value::as_str).map(str::trim).filter(|s| is_valid_lane_id(s))?.to_string();
        let first_user = v.get("firstUser").or_else(|| v.get("topic")).and_then(Value::as_str).unwrap_or_default().to_string();
        let last_user = v.get("lastUser").and_then(Value::as_str).unwrap_or_default().to_string();
        let last_assistant = v.get("lastAssistant").and_then(Value::as_str).unwrap_or_default().to_string();
        let updated_at = v.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
        let last_seen_other_at = v.get("lastSeenOtherAt").and_then(Value::as_i64).unwrap_or(0);
        let route = v.get("route").and_then(Value::as_str).and_then(RoutePreference::parse);
        Some(Self { id, first_user, last_user, last_assistant, updated_at, last_seen_other_at, route })
    }
}

/// Candidate lane presented to the decision router.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneCandidate {
    pub id: String,
    pub first_user: String,
    pub last_user: String,
    pub last_assistant: String,
    pub running: bool,
    pub on_screen: bool,
    pub age_secs: u64,
    pub route: Option<RoutePreference>,
}

/// Outcome of routing an owner prompt to a lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteOutcome {
    Existing(String),
    New,
}

/// Combined lane + runtime routing decision from one bounded decision call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteDecision {
    pub lane: RouteOutcome,
    pub route: RoutePreference,
}

/// Inputs to [`route_prompt`].
pub struct RouteInput<'a> {
    pub prompt: &'a str,
    pub force_new: bool,
    pub viewing_lane: Option<&'a str>,
    pub candidates: &'a [LaneCandidate],
    pub has_decision_model: bool,
    /// True when automatic default mode has both `local` and at least one non-exhausted cloud runtime available.
    pub can_route_runtime: bool,
}

/// In-memory + `.lanes.json`-persisted store of recent lanes for one conversation directory.
#[derive(Default)]
pub struct LaneStore {
    lanes: Vec<LaneRecord>,
    loaded_dir: Option<PathBuf>,
    next_seq: u64,
}

impl LaneStore {
    fn sidecar_path(dir: &Path) -> PathBuf {
        dir.join(SIDECAR)
    }

    pub fn load_if_needed(&mut self, dir: &Path) {
        if self.loaded_dir.as_deref() == Some(dir) {
            return;
        }
        self.lanes.clear();
        self.next_seq = 1;
        self.loaded_dir = Some(dir.to_path_buf());
        let Ok(Some(text)) = crate::private_file::read_text(&Self::sidecar_path(dir)) else { return };
        let Ok(parsed) = serde_json::from_str::<Value>(&text) else { return };
        if let Some(seq) = parsed.get("nextSeq").and_then(Value::as_u64) {
            self.next_seq = seq.max(1);
        }
        if let Some(arr) = parsed.get("lanes").and_then(Value::as_array) {
            for item in arr {
                if let Some(rec) = LaneRecord::from_json(item) {
                    if let Some(n) = rec.id.strip_prefix('l').and_then(|s| s.parse::<u64>().ok()) {
                        self.next_seq = self.next_seq.max(n);
                    }
                    self.lanes.push(rec);
                }
            }
        }
        self.lanes.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        self.lanes.truncate(MAX_ROUTABLE_LANES);
    }

    fn save(&self, dir: &Path) {
        if !dir.exists() {
            return;
        }
        let body = json!({
            "nextSeq": self.next_seq,
            "lanes": self.lanes.iter().map(LaneRecord::to_json).collect::<Vec<_>>(),
        });
        let _ = crate::private_file::write_json_atomic(&Self::sidecar_path(dir), &body);
    }

    pub fn clear(&mut self) {
        self.lanes.clear();
        self.loaded_dir = None;
        self.next_seq = 1;
    }

    /// Allocate the next unique lane id (`"l2"`, `"l3"`, ...; avoids existing & active ids).
    pub fn next_lane_id(&mut self, dir: &Path, active_ids: &HashSet<String>) -> String {
        self.load_if_needed(dir);
        loop {
            self.next_seq = self.next_seq.saturating_add(1).max(2);
            let candidate = format!("l{}", self.next_seq);
            let used = active_ids.contains(&candidate) || self.lanes.iter().any(|l| l.id == candidate);
            if !used {
                return candidate;
            }
        }
    }

    /// Record the start of a user message on `lane`.
    pub fn observe_start(&mut self, dir: &Path, lane: &str, user_text: &str, route: RoutePreference, now_ms: i64) {
        self.load_if_needed(dir);
        let user_summary = compact_line(user_text, LAST_USER_MAX);
        let recorded_route = (route != RoutePreference::Auto).then_some(route);
        if let Some(existing) = self.lanes.iter_mut().find(|l| l.id == lane) {
            if existing.first_user.is_empty() {
                existing.first_user = compact_line(user_text, FIRST_USER_MAX);
            }
            if !user_summary.is_empty() {
                existing.last_user = user_summary;
            }
            if recorded_route.is_some() {
                existing.route = recorded_route;
            }
            existing.updated_at = now_ms;
        } else {
            let first_user = compact_line(user_text, FIRST_USER_MAX);
            self.lanes.push(LaneRecord {
                id: lane.to_string(),
                first_user,
                last_user: user_summary,
                last_assistant: String::new(),
                updated_at: now_ms,
                last_seen_other_at: now_ms,
                route: recorded_route,
            });
        }
        self.lanes.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        self.lanes.truncate(MAX_ROUTABLE_LANES);
        self.save(dir);
    }

    /// Record the assistant's reply summary for `lane`.
    pub fn observe_finish(&mut self, dir: &Path, lane: &str, assistant_text: &str, now_ms: i64) {
        self.load_if_needed(dir);
        let reply_summary = compact_line(assistant_text, LAST_ASSISTANT_MAX);
        if let Some(existing) = self.lanes.iter_mut().find(|l| l.id == lane) {
            if !reply_summary.is_empty() {
                existing.last_assistant = reply_summary;
            }
            existing.updated_at = now_ms;
            self.lanes.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
            self.save(dir);
        }
    }

    /// Build the ordered list of routable candidate lanes (all running lanes + non-expired idle lanes).
    pub fn candidates(&mut self, dir: &Path, running_ids: &HashSet<String>, viewing_lane: Option<&str>, now_ms: i64) -> Vec<LaneCandidate> {
        self.load_if_needed(dir);
        let mut out: Vec<LaneCandidate> = Vec::new();
        let mut seen = HashSet::new();

        for rec in &self.lanes {
            let running = running_ids.contains(&rec.id);
            let age_ms = now_ms.saturating_sub(rec.updated_at);
            if !running && age_ms > LANE_IDLE_EXPIRY_MS {
                continue;
            }
            seen.insert(rec.id.clone());
            out.push(LaneCandidate {
                id: rec.id.clone(),
                first_user: rec.first_user.clone(),
                last_user: rec.last_user.clone(),
                last_assistant: rec.last_assistant.clone(),
                running,
                on_screen: viewing_lane == Some(rec.id.as_str()),
                age_secs: (age_ms.max(0) / 1000) as u64,
                route: rec.route,
            });
            if out.len() >= MAX_ROUTABLE_LANES {
                break;
            }
        }

        // Ensure any running lane not yet persisted is still visible to the router.
        for rid in running_ids {
            if seen.insert(rid.clone()) && out.len() < MAX_ROUTABLE_LANES {
                out.push(LaneCandidate {
                    id: rid.clone(),
                    first_user: String::new(),
                    last_user: String::new(),
                    last_assistant: String::new(),
                    running: true,
                    on_screen: viewing_lane == Some(rid.as_str()),
                    age_secs: 0,
                    route: None,
                });
            }
        }
        out
    }

    /// Compact `<recent-asides>` context listing other lanes updated since `lane` last saw them.
    /// Returns `None` when no other lane has fresh activity (so prompt caches stay identical).
    /// Privacy boundary: never leaks summaries of `Local`-routed lanes into a `Cloud`-routed lane.
    pub fn other_lanes_context(&mut self, dir: &Path, lane: &str, target_route: RoutePreference, now_ms: i64) -> Option<String> {
        self.load_if_needed(dir);
        let last_seen = self.lanes.iter().find(|l| l.id == lane).map_or(0, |l| l.last_seen_other_at);
        let mut max_other_at = last_seen;
        let mut lines = Vec::new();
        for rec in &self.lanes {
            if rec.id == lane {
                continue;
            }
            if target_route == RoutePreference::Cloud && rec.route == Some(RoutePreference::Local) {
                continue;
            }
            let age_ms = now_ms.saturating_sub(rec.updated_at);
            if age_ms > OTHER_LANE_CONTEXT_MS || rec.updated_at <= last_seen {
                continue;
            }
            max_other_at = max_other_at.max(rec.updated_at);
            let detail = if !rec.last_assistant.is_empty() {
                &rec.last_assistant
            } else if !rec.last_user.is_empty() {
                &rec.last_user
            } else {
                continue;
            };
            let title = if rec.first_user.is_empty() { rec.id.as_str() } else { rec.first_user.as_str() };
            lines.push(format!("- {title}: {detail}"));
            if lines.len() >= 3 {
                break;
            }
        }
        if lines.is_empty() {
            return None;
        }
        if let Some(current) = self.lanes.iter_mut().find(|l| l.id == lane) {
            current.last_seen_other_at = max_other_at;
            self.save(dir);
        }
        let body = lines.join("\n").replace("</recent-asides>", "</\\recent-asides>");
        Some(format!(
            "<recent-asides>\nOther recent topics in this conversation (background context only if the owner refers to them):\n{body}\n</recent-asides>"
        ))
    }
}

fn format_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else {
        format!("{}h ago", secs / 3600)
    }
}

/// Choose which lane and runtime preference handle `input.prompt` in one bounded decision call:
/// - Lane routing runs when `!force_new && !candidates.is_empty()` and a decision model is active.
/// - Runtime routing (`local` for private/personal data vs `cloud` for coding/complex/general queries)
///   runs in the same call when `can_route_runtime` is true (automatic default mode with both local
///   and non-exhausted cloud runtimes available).
/// - Without a decision model (or on error/timeout), falls back deterministically (`viewing_lane`,
///   else running lane, else most recent lane) and `RoutePreference::Auto` (local-first `modelOrder`).
pub fn route_prompt(
    input: RouteInput<'_>,
    decide: &impl Fn(&DecisionRequest, &Abort) -> Result<DecisionResponse, String>,
    abort: &Abort,
) -> RouteDecision {
    let fallback_lane = || -> RouteOutcome {
        if input.force_new {
            return RouteOutcome::New;
        }
        if input.candidates.is_empty() {
            return RouteOutcome::Existing(PRIMARY_LANE.to_string());
        }
        if let Some(v) = input.viewing_lane
            && input.candidates.iter().any(|c| c.id == v)
        {
            return RouteOutcome::Existing(v.to_string());
        }
        // Prefer a running lane when falling back without a decision model so legacy
        // single-conversation follow-up/busy semantics stay 100% intact.
        if let Some(running) = input.candidates.iter().find(|c| c.running) {
            return RouteOutcome::Existing(running.id.clone());
        }
        RouteOutcome::Existing(input.candidates[0].id.clone())
    };

    let need_lane = !input.force_new && !input.candidates.is_empty();
    let need_route = input.can_route_runtime;
    if !input.has_decision_model || (!need_lane && !need_route) {
        return RouteDecision { lane: fallback_lane(), route: RoutePreference::Auto };
    }

    let mut questions = Map::new();
    if need_lane {
        let mut criteria = Map::new();
        for c in input.candidates {
            let mut flags = vec![if c.running { "running" } else { "idle" }];
            if c.on_screen {
                flags.push("on screen");
            }
            if let Some(r) = c.route.and_then(RoutePreference::as_str) {
                flags.push(r);
            }
            let age = format_age(c.age_secs);
            let mut desc = format!("[{}, {}]", flags.join(", "), age);
            let mut parts = Vec::new();
            if !c.first_user.is_empty() && !c.last_user.is_empty() && c.first_user != c.last_user {
                parts.push(format!("first_owner=\"{}\"", c.first_user));
                parts.push(format!("last_owner=\"{}\"", c.last_user));
            } else if !c.last_user.is_empty() {
                parts.push(format!("owner=\"{}\"", c.last_user));
            } else if !c.first_user.is_empty() {
                parts.push(format!("owner=\"{}\"", c.first_user));
            }
            if !c.last_assistant.is_empty() {
                parts.push(format!("last_ghost=\"{}\"", c.last_assistant));
            }
            if !parts.is_empty() {
                desc.push(' ');
                desc.push_str(&parts.join(" | "));
            }
            criteria.insert(c.id.clone(), Value::String(desc));
        }
        criteria.insert(
            "new".to_string(),
            Value::String("Starts an unrelated new topic or side question that does not continue or follow up on any lane above".to_string()),
        );
        questions.insert(
            "lane".to_string(),
            json!({
                "type": "choice",
                "instructions": "Which conversation lane does the new owner message belong to? Pick an existing lane id if it continues or follows up on that lane (including short replies like \"yes\", \"what terminal?\", \"make it shorter\", or adding instructions to a running task); pick \"new\" if it asks about an unrelated topic.",
                "criteria": criteria,
            }),
        );
    }

    if need_route {
        questions.insert(
            "route".to_string(),
            json!({
                "type": "choice",
                "instructions": "Route this request to the private \"local\" model or a frontier \"cloud\" model. Pick \"local\" for confidential, personal, or privacy-sensitive requests involving the owner's private local data (notes, emails, chats/WhatsApp/Telegram/Signal, calendar, reminders, contacts, personal files, finances, health, private life). Pick \"cloud\" for coding, debugging, software architecture, complex multi-step reasoning, deep analysis, or general knowledge questions that do not center on private personal data. For a short follow-up (like \"yes\", \"make it shorter\", \"run tests\"), match the lane it continues.",
                "criteria": {
                    "local": "Confidential, personal, or private question needing the owner's private data (notes, email, chats, calendar, reminders, contacts, personal files, finances, health)",
                    "cloud": "Coding, software engineering, debugging, complex reasoning, deep analysis, or general knowledge benefiting from a frontier cloud model",
                },
            }),
        );
    }

    let request = DecisionRequest {
        items: vec![DecisionItem { state: Value::String(format!("New owner message:\n{}", compact_line(input.prompt, 400))), images: Vec::new() }],
        questions,
        batch: false,
    };

    let (bounded, _link) = abort.child();
    let finished = Abort::new();
    let timer_abort = bounded.clone();
    let timer_done = finished.clone();
    std::thread::spawn(move || {
        if !timer_done.wait(ROUTE_TIMEOUT) {
            timer_abort.abort();
        }
    });
    struct FinishTimer(Abort);
    impl Drop for FinishTimer {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _finish = FinishTimer(finished);

    let answers = decide(&request, &bounded).ok().and_then(|resp| {
        let first = resp.results.into_iter().next()?;
        if first["ok"] != Value::Bool(true) {
            return None;
        }
        first.get("answers").cloned()
    });

    let lane = if need_lane {
        let picked = answers.as_ref().and_then(|a| a["lane"]["choice"].as_str());
        match picked {
            Some("new") => RouteOutcome::New,
            Some(id) if input.candidates.iter().any(|c| c.id == id) => RouteOutcome::Existing(id.to_string()),
            _ => fallback_lane(),
        }
    } else {
        fallback_lane()
    };

    let route = if need_route {
        match answers.as_ref().and_then(|a| a["route"]["choice"].as_str()).and_then(RoutePreference::parse) {
            Some(pref) => pref,
            None => match &lane {
                RouteOutcome::Existing(id) => input.candidates.iter().find(|c| c.id == *id).and_then(|c| c.route).unwrap_or(RoutePreference::Auto),
                RouteOutcome::New => RoutePreference::Auto,
            },
        }
    } else {
        RoutePreference::Auto
    };

    RouteDecision { lane, route }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::Usage;

    fn mock_answers(answers: Value) -> DecisionResponse {
        DecisionResponse {
            model: "test-decision".to_string(),
            cloud: false,
            results: vec![json!({ "ok": true, "answers": answers })],
            usage: Usage::default(),
        }
    }

    fn mock_choice(value: &str) -> DecisionResponse {
        mock_answers(json!({ "lane": { "choice": value, "confidence": 0.95 } }))
    }

    #[test]
    fn session_files_preserve_legacy_names_for_main_and_isolate_side_lanes() {
        assert_eq!(session_file(".agy-session", "main"), ".agy-session");
        assert_eq!(session_file(".claude-session", ""), ".claude-session");
        assert_eq!(session_file(".codex-session", "l2"), ".lanes/l2.codex-session");
        assert_eq!(session_file(".agy-session", "l3"), ".lanes/l3.agy-session");
    }

    #[test]
    fn strips_aside_prefix_cleanly() {
        assert_eq!(strip_aside_prefix("? what is 2+2?"), Some("what is 2+2?"));
        assert_eq!(strip_aside_prefix("  ?   weather in Tokyo"), Some("weather in Tokyo"));
        assert_eq!(strip_aside_prefix("???"), None);
        assert_eq!(strip_aside_prefix("?hello"), None);
        assert_eq!(strip_aside_prefix("![image](attachments/a.png)\n? caption"), None);
    }

    #[test]
    fn routes_via_decision_model_and_falls_back_cleanly() {
        let cands = vec![
            LaneCandidate {
                id: "l2".into(),
                first_user: "When is my flight to Tokyo?".into(),
                last_user: "When is my flight?".into(),
                last_assistant: "ANA NH848 tomorrow 10:15 AM.".into(),
                running: false,
                on_screen: true,
                age_secs: 10,
                route: Some(RoutePreference::Local),
            },
            LaneCandidate {
                id: "main".into(),
                first_user: "Refactor auth middleware".into(),
                last_user: "Refactor auth middleware".into(),
                last_assistant: String::new(),
                running: true,
                on_screen: false,
                age_secs: 30,
                route: Some(RoutePreference::Cloud),
            },
        ];

        // 1. Force new without dual-runtime routing bypasses decision model completely.
        let called = std::sync::atomic::AtomicBool::new(false);
        let out = route_prompt(
            RouteInput {
                prompt: "unrelated",
                force_new: true,
                viewing_lane: Some("l2"),
                candidates: &cands,
                has_decision_model: true,
                can_route_runtime: false,
            },
            &|_, _| {
                called.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(mock_choice("main"))
            },
            &Abort::new(),
        );
        assert_eq!(out, RouteDecision { lane: RouteOutcome::New, route: RoutePreference::Auto });
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));

        // 2. Single decision call classifies both lane AND local/cloud runtime preference!
        let out = route_prompt(
            RouteInput {
                prompt: "What terminal?",
                force_new: false,
                viewing_lane: Some("l2"),
                candidates: &cands,
                has_decision_model: true,
                can_route_runtime: true,
            },
            &|req, _| {
                assert!(req.questions.contains_key("lane") && req.questions.contains_key("route"));
                let criteria = &req.questions["lane"]["criteria"];
                assert!(criteria["main"].as_str().unwrap().contains("owner=\"Refactor auth middleware\""));
                assert!(criteria["l2"].as_str().unwrap().contains("first_owner=\"When is my flight to Tokyo?\" | last_owner=\"When is my flight?\""));
                Ok(mock_answers(json!({
                    "lane": { "choice": "l2", "confidence": 0.98 },
                    "route": { "choice": "local", "confidence": 0.95 },
                })))
            },
            &Abort::new(),
        );
        assert_eq!(out, RouteDecision { lane: RouteOutcome::Existing("l2".into()), route: RoutePreference::Local });

        // 3. Turn 1 (empty candidates) or explicit aside with dual runtimes asks only `"route"`.
        let out = route_prompt(
            RouteInput {
                prompt: "Write a lock-free ring buffer in Rust",
                force_new: false,
                viewing_lane: None,
                candidates: &[],
                has_decision_model: true,
                can_route_runtime: true,
            },
            &|req, _| {
                assert!(!req.questions.contains_key("lane") && req.questions.contains_key("route"));
                Ok(mock_answers(json!({ "route": { "choice": "cloud", "confidence": 0.97 } })))
            },
            &Abort::new(),
        );
        assert_eq!(out, RouteDecision { lane: RouteOutcome::Existing("main".into()), route: RoutePreference::Cloud });

        // 4. Decision model picks "new" + "cloud" for unrelated coding question.
        let out = route_prompt(
            RouteInput {
                prompt: "Explain TCP BBR",
                force_new: false,
                viewing_lane: Some("l2"),
                candidates: &cands,
                has_decision_model: true,
                can_route_runtime: true,
            },
            &|_, _| Ok(mock_answers(json!({ "lane": { "choice": "new" }, "route": { "choice": "cloud" } }))),
            &Abort::new(),
        );
        assert_eq!(out, RouteDecision { lane: RouteOutcome::New, route: RoutePreference::Cloud });

        // 5. Without decision model: falls back to running lane + Auto.
        let out = route_prompt(
            RouteInput {
                prompt: "Anything",
                force_new: false,
                viewing_lane: None,
                candidates: &cands,
                has_decision_model: false,
                can_route_runtime: true,
            },
            &|_, _| Err("unused".into()),
            &Abort::new(),
        );
        assert_eq!(out, RouteDecision { lane: RouteOutcome::Existing("main".into()), route: RoutePreference::Auto });

        // 6. Decision error falls back cleanly (preserving matched lane's previous route).
        let out = route_prompt(
            RouteInput {
                prompt: "Anything",
                force_new: false,
                viewing_lane: Some("l2"),
                candidates: &cands,
                has_decision_model: true,
                can_route_runtime: true,
            },
            &|_, _| Err("boom".into()),
            &Abort::new(),
        );
        assert_eq!(out, RouteDecision { lane: RouteOutcome::Existing("l2".into()), route: RoutePreference::Local });
    }

    #[test]
    fn lane_store_persists_expires_and_emits_fresh_cross_lane_breadcrumbs() {
        let dir = std::env::temp_dir().join(format!("ghost-lanes-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();

        let mut store = LaneStore::default();
        store.observe_start(&dir, "main", "Refactor auth middleware", RoutePreference::Cloud, 1_000_000);
        store.observe_finish(&dir, "main", "Updated auth.rs and tests pass.", 1_010_000);
        let id2 = store.next_lane_id(&dir, &HashSet::new());
        assert_eq!(id2, "l2");
        store.observe_start(&dir, &id2, "When is my flight to Tokyo?", RoutePreference::Local, 1_020_000);
        store.observe_finish(&dir, &id2, "ANA NH848 tomorrow 10:15 AM from SFO.", 1_025_000);

        // Reload from disk in a fresh store to prove persistence across restarts.
        let mut reloaded = LaneStore::default();
        let cands = reloaded.candidates(&dir, &HashSet::new(), Some("l2"), 1_030_000);
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].id, "l2");
        assert_eq!(cands[0].route, Some(RoutePreference::Local));
        assert!(cands[0].on_screen);
        assert_eq!(cands[1].id, "main");
        assert_eq!(cands[1].route, Some(RoutePreference::Cloud));

        // Privacy boundary: a Local lane's summary is NOT injected into a Cloud lane!
        assert!(reloaded.other_lanes_context(&dir, "main", RoutePreference::Cloud, 1_030_000).is_none());

        // A Local lane (or Auto lane) DOES receive fresh cross-lane context once, then suppresses duplicates.
        let ctx = reloaded.other_lanes_context(&dir, "main", RoutePreference::Auto, 1_030_000).unwrap();
        assert!(ctx.contains("When is my flight to Tokyo?"));
        assert!(ctx.contains("ANA NH848 tomorrow 10:15 AM from SFO."));
        assert!(reloaded.other_lanes_context(&dir, "main", RoutePreference::Auto, 1_031_000).is_none());

        // Expired idle lanes drop out after LANE_IDLE_EXPIRY_MS unless running.
        let far_future = 1_030_000 + LANE_IDLE_EXPIRY_MS + 10_000;
        assert!(reloaded.candidates(&dir, &HashSet::new(), None, far_future).is_empty());
        let running = HashSet::from(["main".to_string()]);
        let running_only = reloaded.candidates(&dir, &running, None, far_future);
        assert_eq!(running_only.len(), 1);
        assert_eq!(running_only[0].id, "main");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
