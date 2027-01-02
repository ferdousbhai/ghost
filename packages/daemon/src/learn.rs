//! Native symbolic owner-approximation feedback miner (`ghost instructions learn`).
//!
//! Incrementally extracts high-signal owner corrections, pushback, style edits,
//! scope cuts, why-probes, repeated `ask_question` choices, and decision-model
//! override counts across Ghost's own conversation logs/archives, `decisions.jsonl`,
//! `lanes_audit.jsonl`, `for-you/state.sqlite`, and any locally present
//! coding-agent logs (Antigravity CLI, Claude Code, Codex).
//!
//! Strictly read-only by default: `$XDG_STATE_HOME/ghost/learn-cursor.json` is
//! written only with `--advance`, and `$XDG_STATE_HOME/ghost/rejected_rules.jsonl`
//! is written only with `--reject <rule>`. Both state files are written atomically
//! with mode `0600` inside a mode `0700` directory.
use crate::clock;
use crate::conversation_log::{AssistantPart, LOG_FILENAME, LogEntry, Origin, archive_session_path, list_archived_session_ids, parse_entry};
use crate::env::Env;
use crate::home::{DECISION_OVERRIDES_FILENAME, DECISIONS_FILENAME, LANES_AUDIT_FILENAME, WORLD_DIRNAME, resolve_home_dir};
use crate::private_file::{ensure_private_dir, read_state_text, read_text, write_json_atomic, write_text_atomic};
use crate::text;
use crate::xdg::{Base, base_dir};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

const CURSOR_VERSION: u64 = 1;
const CURSOR_FILENAME: &str = "learn-cursor.json";
const REJECTED_RULES_FILENAME: &str = "rejected_rules.jsonl";
const FOR_YOU_STATE_SQLITE_FILENAME: &str = "state.sqlite";
pub const DEFAULT_MAX_SIGNALS: usize = 40;
pub const DEFAULT_MIN_SIGNALS: usize = 10;
pub const HIGH_VOLUME_SIGNALS: usize = 40;
pub const OVERRIDE_THRESHOLD: usize = 15;
const DEFAULT_LOOKBACK_MS: i64 = 7 * 86_400_000;
const MTIME_SLACK_MS: i64 = 60_000;
const CURSOR_RETENTION_MS: i64 = 30 * 86_400_000;
const MAX_CURSOR_FILES: usize = 1_500;
const MAX_USER_TEXT_CHARS: usize = 600;
const MAX_ASSISTANT_CHARS: usize = 280;
const MAX_DECISION_TEXT_CHARS: usize = 160;
const REPEAT_DECISION_MIN: usize = 3;
const HEAVY_TURN_MIN_CALLS: usize = 15;
const STALE_SKILL_AGE_MS: i64 = 30 * 86_400_000;
const TRIVIAL_BINS: &[&str] = &[
    "echo", "cd", "cat", "ls", "head", "tail", "true", "false", "test", "printf", "pwd", "mkdir", "sleep", "for", "if", "while", "bash", "sh",
    "grep", "rg", "sed", "awk", "jq", "find", "xargs",
];

const CONTROL_SLASH_CMDS: &[&str] = &[
    "/clear",
    "/compact",
    "/effort",
    "/model",
    "/resume",
    "/help",
    "/cost",
    "/status",
    "/exit",
    "/login",
    "/permissions",
    "/mcp",
    "/init",
    "/config",
    "/doctor",
];

const BARE_FILLER: &[&str] = &[
    "continue",
    "keep going",
    "go",
    "go ahead",
    "ok",
    "okay",
    "k",
    "yes",
    "yep",
    "yeah",
    "yup",
    "y",
    "no",
    "nope",
    "n",
    "nice",
    "cool",
    "great",
    "thanks",
    "thank you",
    "thx",
    "ty",
    "done",
    "resume",
    "lgtm",
    "sounds good",
    "makes sense",
    "good",
    "true",
    "sure",
    "commit",
    "push",
    "commit and push",
    "commit & push",
    "approved",
    "proceed",
    "ship it",
    "do it",
    "please proceed",
];

const GHOST_AUTOMATED_PREFIXES: &[&str] = &[
    "<ghost-instructions>",
    "for you has ",
    "daily review:",
    "these arrived since you last heard from the owner",
    "curated by your decision model",
    "<inbox>",
    "<for-you>",
    "wrap up and hand off this thread:",
];

const SWARM_OR_AGENT_MARKERS: &[&str] =
    &["you have just started. your assignment", "recorded on the board as #", "<swarm_worker>", "[swarm] new board message", "<workflow_task>"];

const PROBE_MARKERS: &[&str] = &[
    "/tmp/ghost-",
    "reply with exactly ok",
    "reply with just",
    "respond with exactly",
    "echo probe_ok",
    "list the exact names of all tools declared",
    "list all declared tool names",
    "use the ask_question tool right now",
    "use your askuserquestion tool right now",
    "use askuserquestion right now",
    "do these 2 steps: 1) call update_steps",
    "first call update_steps",
    "remember the codeword",
    "live-coding algorave dj",
    "algorave studio window",
];

const COMPACTION_MARKERS: &[&str] =
    &["<context_summary>", "this session is being continued from a previous conversation", "the conversation is summarized below"];

const CLAUDE_SYSTEM_PREFIXES: &[&str] = &[
    "<task-notification>",
    "<local-command-caveat>",
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<system-reminder>",
    "[request interrupted by user",
];

const CODEX_INJECTED_PREFIXES: &[&str] = &[
    "<environment_context>",
    "<external_codex_apps_",
    "<in-app-browser-context",
    "<hook_prompt",
    "<prior-conversation>",
    "<user_instructions>",
    "<permissions instructions>",
    "<instructions>",
    "<turn_aborted>",
    "# agents.md instructions",
];

const CRASH_HOOK_PREFIXES: &[&str] =
    &["a process crashed on this omarchy machine and i want to know why.", "a process crashed on this machine and i want to know why."];

const PUSHBACK_PHRASES: &[&str] = &[
    "actually",
    "wrong",
    "incorrect",
    "not right",
    "doesn't make sense",
    "doesnt make sense",
    "makes no sense",
    "shouldn't",
    "should not",
    "don't need",
    "dont need",
    "don't want",
    "dont want",
    "don't care",
    "dont care",
    "no need",
    "stop",
    "confused",
    "irrelevant",
    "generic",
    "low quality",
    "slop",
    "overkill",
    "too much",
    "too long",
    "too verbose",
    "weird",
    "strange",
    "annoying",
    "don't like",
    "dont like",
    "not working",
    "broken",
    "missed",
    "instead",
    "rather than",
    "are you sure",
    "did you actually",
    "things to fix",
    "audit for",
    "audit any other",
    "too complicated",
    "overengineered",
];

const COPY_STYLE_PHRASES: &[&str] = &[
    "smells like ai",
    "ai writing",
    "ai generated",
    "ai-generated",
    "ai slop",
    "my style",
    "writing style",
    "voice",
    "tone",
    "phrasing",
    "wording",
    "less text",
    "too much text",
    "cut out words",
    "more concise",
    "concise",
    "minimalist",
    "rename",
    "cleaner",
    "clarify",
    "delete that",
    "can go",
    "ui copy",
    "site copy",
    "marketing copy",
    "copywriting",
    "label",
    "labels",
    "hint",
    "hints",
    "jargon",
    "wordy",
    "rewrite",
    "rephrase",
    "shorter",
    "too formal",
    "too casual",
];

const QUOTED_EDIT_VERBS: &[&str] =
    &["can go", "delete", "remove", "cut", "fix", "irrelevant", "smells", "confused", "replace", "wrong", "weird", "rewrite", "reword"];

const SCOPE_CUT_PHRASES: &[&str] = &[
    "can go",
    "delete",
    "remove",
    "drop",
    "cut",
    "strip",
    "skip",
    "skipping",
    "retire",
    "prune",
    "simplify",
    "simpler",
    "minimal",
    "minimalist",
    "no need",
    "don't need",
    "dont need",
    "unnecessary",
    "irrelevant",
    "instead of",
    "don't add",
    "dont add",
    "keep only",
    "what else can we cut",
    "fewer",
    "no new",
    "not worth",
    "little value",
    "less text",
    "cut out",
    "archive it",
    "archive that",
    "archive this",
    "leave out",
    "don't bother",
    "dont bother",
];

const DECISION_OVERRIDE_PHRASES: &[&str] = &[
    "going forward",
    "from now on",
    "always",
    "never",
    "fundamentally",
    "ultimately",
    "let's go with",
    "lets go with",
    "agree with",
    "yes to all",
    "i want",
    "we want",
    "we actually want",
    "we should",
    "ghost should",
    "agents should",
    "agent should",
    "should not",
    "must not",
    "that's fine",
    "thats fine",
    "prefer",
    "override",
    "standing",
    "policy",
    "default to",
    "make sure you",
    "remember to",
    "do not",
    "don't ever",
    "dont ever",
    "by default",
    "rule of thumb",
];

const WHY_PROBE_PHRASES: &[&str] = &[
    "why",
    "how come",
    "what's the problem",
    "whats the problem",
    "any other reason",
    "any reason",
    "explain",
    "how is it supposed",
    "what is the key lesson",
    "how can we",
    "wondering if",
    "i wonder if",
    "is there a reason",
];

const STEERING_QUESTION_WORDS: &[&str] = &["should", "would", "could", "can we", "is there", "what if", "worth", "better"];

/// All filesystem roots discovered from XDG / `$HOME`, with zero hardcoded user paths.
#[derive(Debug, Clone)]
pub struct LearnPaths {
    pub ghost_data_dir: PathBuf,
    pub ghost_state_dir: PathBuf,
    pub for_you_data_dir: PathBuf,
    pub agy_dir: PathBuf,
    pub claude_dir: PathBuf,
    pub codex_dir: PathBuf,
}

impl LearnPaths {
    pub fn discover(env: &Env, home: &Path) -> Self {
        let xdg_data = base_dir(env, Base::Data, home);
        let xdg_state = base_dir(env, Base::State, home);
        let ghost_data_dir = resolve_home_dir(env, home);
        Self {
            ghost_data_dir,
            ghost_state_dir: xdg_state.join("ghost"),
            for_you_data_dir: xdg_data.join("for-you"),
            agy_dir: home.join(".gemini").join("antigravity-cli").join("brain"),
            claude_dir: home.join(".claude").join("projects"),
            codex_dir: home.join(".codex").join("sessions"),
        }
    }

    pub fn cursor_file(&self) -> PathBuf {
        self.ghost_state_dir.join(CURSOR_FILENAME)
    }

    pub fn rejected_rules_file(&self) -> PathBuf {
        self.ghost_state_dir.join(REJECTED_RULES_FILENAME)
    }
}

#[derive(Debug, Clone)]
pub struct LearnOptions {
    pub since_ms: Option<i64>,
    pub advance: bool,
    pub max_signals: usize,
    pub min_signals: usize,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedRule {
    pub recorded_at: String,
    pub rule: String,
    pub normalized: String,
}

impl RejectedRule {
    pub fn to_json(&self) -> Value {
        json!({
            "recordedAt": self.recorded_at,
            "rule": self.rule,
            "normalized": self.normalized,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectReport {
    pub path: PathBuf,
    pub written: bool,
    pub recorded: Vec<RejectedRule>,
    pub skipped_duplicates: Vec<String>,
    pub rejected_rules: Vec<RejectedRule>,
}

impl RejectReport {
    pub fn to_json(&self) -> Value {
        json!({
            "rejectedPath": self.path.display().to_string(),
            "written": self.written,
            "recorded": self.recorded.iter().map(RejectedRule::to_json).collect::<Vec<_>>(),
            "skippedDuplicates": self.skipped_duplicates,
            "rejectedRules": self.rejected_rules.iter().map(RejectedRule::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn render_human(&self) -> String {
        let mut parts = Vec::new();
        if !self.recorded.is_empty() {
            let n = self.recorded.len();
            parts.push(format!("Recorded {n} rejected rule{}.", if n == 1 { "" } else { "s" }));
        }
        if !self.skipped_duplicates.is_empty() {
            let n = self.skipped_duplicates.len();
            if self.recorded.is_empty() {
                parts.push(format!("Already rejected ({n} duplicate{} skipped).", if n == 1 { "" } else { "s" }));
            } else {
                parts.push(format!("({n} duplicate{} skipped)", if n == 1 { "" } else { "s" }));
            }
        }
        if parts.is_empty() { "No rejected rules recorded.\n".to_string() } else { format!("{}\n", parts.join(" ")) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    pub source: &'static str,
    pub session_id: String,
    pub timestamp: String,
    pub ts_ms: i64,
    pub score: u32,
    pub categories: Vec<&'static str>,
    pub user_text: String,
    pub prior_assistant: String,
}

impl Signal {
    pub fn to_json(&self) -> Value {
        json!({
            "source": self.source,
            "sessionId": self.session_id,
            "timestamp": self.timestamp,
            "score": self.score,
            "categories": self.categories,
            "userText": self.user_text,
            "priorAssistant": self.prior_assistant,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatedDecision {
    pub question: String,
    pub picked: Vec<String>,
    pub other: Option<String>,
    pub count: usize,
    pub last_at: String,
    last_ts_ms: i64,
}

impl RepeatedDecision {
    pub fn to_json(&self) -> Value {
        json!({
            "question": self.question,
            "picked": self.picked,
            "other": self.other,
            "count": self.count,
            "lastAt": self.last_at,
        })
    }

    fn choice_display(&self) -> String {
        let mut label = self.picked.join(", ");
        if let Some(other) = self.other.as_deref().filter(|s| !s.is_empty()) {
            if label.is_empty() {
                label = other.to_string();
            } else {
                label.push_str(&format!(" ({other})"));
            }
        }
        label
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GhostSourceStats {
    pub files_scanned: usize,
    pub turns_examined: usize,
    pub signals: usize,
    pub decisions_new: usize,
}

impl GhostSourceStats {
    fn to_json(&self) -> Value {
        json!({
            "filesScanned": self.files_scanned,
            "turnsExamined": self.turns_examined,
            "signals": self.signals,
            "decisionsNew": self.decisions_new,
        })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AgentSourceStats {
    pub files_scanned: usize,
    pub sessions_kept: usize,
    pub sessions_filtered: usize,
    pub turns_examined: usize,
    pub signals: usize,
}

impl AgentSourceStats {
    fn to_json(&self) -> Value {
        json!({
            "filesScanned": self.files_scanned,
            "sessionsKept": self.sessions_kept,
            "sessionsFiltered": self.sessions_filtered,
            "turnsExamined": self.turns_examined,
            "signals": self.signals,
        })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SourcesSummary {
    pub ghost: GhostSourceStats,
    pub agy: AgentSourceStats,
    pub claude: AgentSourceStats,
    pub codex: AgentSourceStats,
}

impl SourcesSummary {
    fn to_json(&self) -> Value {
        json!({
            "ghost": self.ghost.to_json(),
            "agy": self.agy.to_json(),
            "claude": self.claude.to_json(),
            "codex": self.codex.to_json(),
        })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AuditSummary {
    pub threshold: usize,
    pub for_you_overrides: usize,
    pub for_you_total: usize,
    pub ghost_lanes_overrides: usize,
    pub ghost_lanes_total: usize,
    pub pending_overrides_total: usize,
    pub decision_flywheel_ready: bool,
    /// Override sources that could not be read; the counts leave them out.
    pub unavailable: Vec<String>,
}

impl AuditSummary {
    fn to_json(&self) -> Value {
        json!({
            "threshold": self.threshold,
            "forYouOverrides": self.for_you_overrides,
            "forYouTotal": self.for_you_total,
            "ghostLanesOverrides": self.ghost_lanes_overrides,
            "ghostLanesTotal": self.ghost_lanes_total,
            "pendingOverridesTotal": self.pending_overrides_total,
            "decisionFlywheelReady": self.decision_flywheel_ready,
            "unavailable": self.unavailable,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadinessSummary {
    pub signals_total: usize,
    pub min_signals: usize,
    pub high_volume_signals: usize,
    pub ready: bool,
    pub urgency: &'static str,
    pub reason: &'static str,
}

impl ReadinessSummary {
    fn compute(signals_total: usize, min_signals: usize, has_repeated_decisions: bool, decision_flywheel_ready: bool) -> Self {
        let ready = signals_total >= min_signals || has_repeated_decisions || decision_flywheel_ready;
        let (urgency, reason) = if !ready {
            ("none", "insufficient_data")
        } else if decision_flywheel_ready {
            ("high", "override_threshold")
        } else if has_repeated_decisions {
            ("high", "repeated_decisions")
        } else if signals_total >= HIGH_VOLUME_SIGNALS {
            ("high", "high_volume")
        } else {
            ("normal", "weekly_threshold")
        };
        Self { signals_total, min_signals, high_volume_signals: HIGH_VOLUME_SIGNALS, ready, urgency, reason }
    }

    fn to_json(&self) -> Value {
        json!({
            "signalsTotal": self.signals_total,
            "minSignals": self.min_signals,
            "highVolumeSignals": self.high_volume_signals,
            "ready": self.ready,
            "urgency": self.urgency,
            "reason": self.reason,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillCandidate {
    pub tools: Vec<String>,
    pub turns: usize,
    pub max_calls: usize,
}

impl SkillCandidate {
    fn to_json(&self) -> Value {
        json!({ "tools": self.tools, "turns": self.turns, "maxCalls": self.max_calls })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapFix {
    pub binary: String,
    pub count: usize,
    pub failed_cmd: String,
    pub recovered_cmd: String,
}

impl MapFix {
    fn to_json(&self) -> Value {
        json!({ "binary": self.binary, "count": self.count, "failedCmd": self.failed_cmd, "recoveredCmd": self.recovered_cmd })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailingSkill {
    pub name: String,
    pub runs: usize,
    pub failures: usize,
}

impl FailingSkill {
    fn to_json(&self) -> Value {
        json!({ "name": self.name, "runs": self.runs, "failures": self.failures })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WorldSignals {
    pub skill_candidates: Vec<SkillCandidate>,
    pub map_fixes: Vec<MapFix>,
    pub failing_skills: Vec<FailingSkill>,
    pub stale_skills: Vec<String>,
}

impl WorldSignals {
    pub fn is_empty(&self) -> bool {
        self.skill_candidates.is_empty() && self.map_fixes.is_empty() && self.failing_skills.is_empty() && self.stale_skills.is_empty()
    }

    fn to_json(&self) -> Value {
        json!({
            "skillCandidates": self.skill_candidates.iter().map(SkillCandidate::to_json).collect::<Vec<_>>(),
            "mapFixes": self.map_fixes.iter().map(MapFix::to_json).collect::<Vec<_>>(),
            "failingSkills": self.failing_skills.iter().map(FailingSkill::to_json).collect::<Vec<_>>(),
            "staleSkills": self.stale_skills,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearnReport {
    pub since: String,
    pub cursor_written: bool,
    pub elapsed_ms: u64,
    pub readiness: ReadinessSummary,
    pub sources: SourcesSummary,
    pub signals: Vec<Signal>,
    pub repeated_decisions: Vec<RepeatedDecision>,
    pub audit: AuditSummary,
    pub rejected_rules: Vec<RejectedRule>,
    pub world_signals: WorldSignals,
}

impl LearnReport {
    pub fn to_json(&self) -> Value {
        json!({
            "since": self.since,
            "cursorWritten": self.cursor_written,
            "elapsedMs": self.elapsed_ms,
            "readiness": self.readiness.to_json(),
            "sources": self.sources.to_json(),
            "signals": self.signals.iter().map(Signal::to_json).collect::<Vec<_>>(),
            "repeatedDecisions": self.repeated_decisions.iter().map(RepeatedDecision::to_json).collect::<Vec<_>>(),
            "audit": self.audit.to_json(),
            "rejectedRules": self.rejected_rules.iter().map(RejectedRule::to_json).collect::<Vec<_>>(),
            "worldSignals": self.world_signals.to_json(),
        })
    }

    pub fn render_human(&self) -> String {
        let cursor_state = if self.cursor_written { "cursor advanced" } else { "cursor unchanged" };
        let mut out = format!("Learned signals since {} ({}ms, {cursor_state})\n", self.since, self.elapsed_ms);
        let ready_label = if self.readiness.ready { "ready" } else { "not ready" };
        out.push_str(&format!(
            "Readiness: {ready_label} (urgency: {}, reason: {}; {} total signals, min {}, high {})\n",
            self.readiness.urgency,
            self.readiness.reason,
            self.readiness.signals_total,
            self.readiness.min_signals,
            self.readiness.high_volume_signals,
        ));
        out.push_str(&format!(
            "Sources: ghost {} ({} turns), agy {} ({} turns), claude {} ({} turns), codex {} ({} turns)\n",
            self.sources.ghost.signals,
            self.sources.ghost.turns_examined,
            self.sources.agy.signals,
            self.sources.agy.turns_examined,
            self.sources.claude.signals,
            self.sources.claude.turns_examined,
            self.sources.codex.signals,
            self.sources.codex.turns_examined,
        ));
        let readiness = if self.audit.decision_flywheel_ready { "READY for ghost-decision retraining" } else { "below retraining threshold" };
        out.push_str(&format!(
            "Overrides: {}/{} pending (for-you: {}, ghost lanes: {}) — {readiness}\n",
            self.audit.pending_overrides_total, self.audit.threshold, self.audit.for_you_overrides, self.audit.ghost_lanes_overrides,
        ));
        for missing in &self.audit.unavailable {
            out.push_str(&format!("Overrides not counted: {missing}\n"));
        }
        if !self.rejected_rules.is_empty() {
            out.push_str(&format!("Rejected rules: {} stored\n", self.rejected_rules.len()));
        }
        if !self.repeated_decisions.is_empty() {
            out.push_str("\nRepeated decisions (3+):\n");
            for item in &self.repeated_decisions {
                out.push_str(&format!("  {}x  {} -> {}\n", item.count, item.question, item.choice_display()));
            }
        }
        if !self.world_signals.is_empty() {
            out.push_str("\nWorld signals:\n");
            for cand in &self.world_signals.skill_candidates {
                out.push_str(&format!(
                    "  skill candidate: [{}] ({} heavy turn{}, max {} calls)\n",
                    cand.tools.join(", "),
                    cand.turns,
                    if cand.turns == 1 { "" } else { "s" },
                    cand.max_calls,
                ));
            }
            for fix in &self.world_signals.map_fixes {
                out.push_str(&format!("  map fix ({}x {}): `{}` -> `{}`\n", fix.count, fix.binary, fix.failed_cmd, fix.recovered_cmd));
            }
            for bad in &self.world_signals.failing_skills {
                out.push_str(&format!("  failing skill: {} ({}/{} runs failed)\n", bad.name, bad.failures, bad.runs));
            }
            if !self.world_signals.stale_skills.is_empty() {
                out.push_str(&format!("  stale skills (unused >30d): {}\n", self.world_signals.stale_skills.join(", ")));
            }
        }
        if self.signals.is_empty() {
            out.push_str(&format!("\nNo high-signal feedback found since {}.\n", self.since));
        } else {
            out.push_str(&format!("\nSignals ({}):\n", self.signals.len()));
            for sig in &self.signals {
                let ts = sig.timestamp.get(..16).unwrap_or(&sig.timestamp).replace('T', " ");
                out.push_str(&format!("  [{}] {} {} ({}): {}\n", sig.score, sig.source, ts, sig.categories.join(", "), sig.user_text));
                if !sig.prior_assistant.is_empty() {
                    out.push_str(&format!("      re: {}\n", text::clean_line(&sig.prior_assistant, 140)));
                }
            }
        }
        out
    }
}

// ── Normalization & rejected rules ──────────────────────────────────────

/// Normalize a rule or decision text for deduplication: lowercase, collapsed spaces, stripped edge punctuation.
pub fn normalize_rule(rule: &str) -> String {
    let lowered = text::clean_line(rule, usize::MAX).to_lowercase();
    let trimmed = lowered
        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '-' | '*' | '•' | '"' | '\'' | '`'))
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '.' | ',' | ';' | ':' | '!' | '?'));
    text::clean_line(trimmed, usize::MAX)
}

pub fn load_rejected_rules(path: &Path) -> Result<Vec<RejectedRule>, String> {
    let Some(raw) = read_state_text(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))? else {
        return Ok(Vec::new());
    };
    let mut seen = HashSet::new();
    let mut rules = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let rule = obj.get("rule").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if rule.is_empty() {
            continue;
        }
        let normalized = obj
            .get("normalized")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| normalize_rule(rule));
        if normalized.is_empty() || !seen.insert(normalized.clone()) {
            continue;
        }
        let recorded_at = obj.get("recordedAt").or_else(|| obj.get("recorded_at")).and_then(Value::as_str).unwrap_or("").to_string();
        rules.push(RejectedRule { recorded_at, rule: rule.to_string(), normalized });
    }
    Ok(rules)
}

pub fn record_rejected_rules(path: &Path, raw_rules: &[String], now_ms: i64) -> Result<RejectReport, String> {
    let mut existing = load_rejected_rules(path)?;
    let mut seen: HashSet<String> = existing.iter().map(|r| r.normalized.clone()).collect();
    let mut recorded = Vec::new();
    let mut skipped_duplicates = Vec::new();
    let ts = clock::iso(now_ms);

    for raw in raw_rules {
        let rule = raw.trim();
        let normalized = normalize_rule(rule);
        if rule.is_empty() || normalized.is_empty() {
            continue;
        }
        if !seen.insert(normalized.clone()) {
            skipped_duplicates.push(rule.to_string());
            continue;
        }
        let entry = RejectedRule { recorded_at: ts.clone(), rule: rule.to_string(), normalized };
        existing.push(entry.clone());
        recorded.push(entry);
    }

    let written = !recorded.is_empty();
    if written {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ensure_private_dir(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
        }
        let body = format!("{}\n", existing.iter().map(|r| r.to_json().to_string()).collect::<Vec<_>>().join("\n"));
        write_text_atomic(path, &body).map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    }

    Ok(RejectReport { path: path.to_path_buf(), written, recorded, skipped_duplicates, rejected_rules: existing })
}

// ── Incremental cursor ──────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct FileCursor {
    mtime_ns: i64,
    size: u64,
    offset: u64,
    is_human: bool,
    last_assistant: String,
}

impl FileCursor {
    fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let mtime_ns = obj.get("mtimeNs").or_else(|| obj.get("mtime_ns")).and_then(Value::as_i64)?;
        let size = obj.get("size").and_then(Value::as_u64)?;
        let offset = obj.get("offset").and_then(Value::as_u64)?;
        let is_human = obj.get("isHuman").or_else(|| obj.get("is_human")).and_then(Value::as_bool).unwrap_or(true);
        let last_assistant = obj.get("lastAssistant").or_else(|| obj.get("last_assistant")).and_then(Value::as_str).unwrap_or("").to_string();
        Some(Self { mtime_ns, size, offset, is_human, last_assistant })
    }

    fn to_json(&self) -> Value {
        json!({
            "mtimeNs": self.mtime_ns,
            "size": self.size,
            "offset": self.offset,
            "isHuman": self.is_human,
            "lastAssistant": self.last_assistant,
        })
    }

    fn matches(&self, mtime_ns: i64, size: u64) -> bool {
        self.mtime_ns == mtime_ns && self.size == size
    }
}

#[derive(Debug, Clone)]
struct LearnCursor {
    last_run_ms: Option<i64>,
    files: BTreeMap<String, FileCursor>,
}

/// Where the last run ended; an error when that is written but does not read, as a guess would skip turns.
fn load_cursor(path: &Path) -> Result<Option<LearnCursor>, String> {
    let wrong = |why: String| format!("Cannot read {}: {why}. Move it away to look back over the default window.", path.display());
    let Some(raw) = read_text(path).map_err(|e| wrong(e.to_string()))? else { return Ok(None) };
    let obj = serde_json::from_str::<Map<String, Value>>(&raw).map_err(|e| wrong(e.to_string()))?;
    let last_run_ms = obj.get("lastRunAt").or_else(|| obj.get("last_run_at")).and_then(parse_timestamp_value);
    let mut files = BTreeMap::new();
    if let Some(map) = obj.get("files").and_then(Value::as_object) {
        for (k, v) in map {
            if let Some(entry) = FileCursor::from_json(v) {
                files.insert(k.clone(), entry);
            }
        }
    }
    Ok(Some(LearnCursor { last_run_ms, files }))
}

fn save_cursor(path: &Path, now_ms: i64, files: BTreeMap<String, FileCursor>) -> Result<(), String> {
    let min_mtime_ns = now_ms.saturating_sub(CURSOR_RETENTION_MS).saturating_mul(1_000_000);
    let mut kept: Vec<(String, FileCursor)> =
        files.into_iter().filter(|(key, entry)| entry.mtime_ns >= min_mtime_ns && Path::new(key).is_file()).collect();
    if kept.len() > MAX_CURSOR_FILES {
        kept.sort_by_key(|a| std::cmp::Reverse(a.1.mtime_ns));
        kept.truncate(MAX_CURSOR_FILES);
    }
    kept.sort_by(|a, b| a.0.cmp(&b.0));

    let mut file_map = Map::new();
    for (k, mut entry) in kept {
        entry.last_assistant = text::clean_line(&entry.last_assistant, MAX_ASSISTANT_CHARS);
        file_map.insert(k, entry.to_json());
    }
    let payload = json!({
        "version": CURSOR_VERSION,
        "lastRunAt": clock::iso(now_ms),
        "files": Value::Object(file_map),
    });
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    write_json_atomic(path, &payload).map_err(|e| format!("Cannot write {}: {e}", path.display()))
}

// ── Low-level helpers ───────────────────────────────────────────────────

fn file_mtime_ns_and_ms(meta: &Metadata) -> (i64, i64) {
    let secs = meta.mtime();
    let nsec = meta.mtime_nsec();
    let ns = secs.saturating_mul(1_000_000_000).saturating_add(nsec);
    let ms = secs.saturating_mul(1_000).saturating_add(nsec / 1_000_000);
    (ns, ms)
}

fn parse_timestamp_value(v: &Value) -> Option<i64> {
    match v {
        Value::String(s) => clock::parse_rfc3339(s),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i <= 0 {
                    return None;
                }
                Some(if i > 100_000_000_000 { i } else { i.saturating_mul(1_000) })
            } else {
                n.as_f64().filter(|f| f.is_finite() && *f > 0.0).map(|f| if f > 1e11 { f as i64 } else { (f * 1000.0) as i64 })
            }
        }
        _ => None,
    }
}

/// Fast byte-slice substring check using `iter().position()` for first-byte skipping.
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    if needle.len() > haystack.len() {
        return false;
    }
    let mut start = 0;
    let limit = haystack.len() - rest.len();
    while let Some(pos) = haystack[start..limit].iter().position(|&b| b == first) {
        let idx = start + pos;
        if haystack[idx + 1..idx + 1 + rest.len()] == *rest {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Match `needle` (already lowercase) in `haystack_lower` with ASCII word boundaries on word edges.
fn contains_word_phrase(haystack_lower: &str, needle: &str) -> bool {
    let h = haystack_lower.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return false;
    }
    let need_start_boundary = is_word_byte(n[0]);
    let need_end_boundary = is_word_byte(n[n.len() - 1]);
    let mut start = 0;
    while let Some(rel) = haystack_lower[start..].find(needle) {
        let idx = start + rel;
        let end = idx + n.len();
        let left_ok = !need_start_boundary || idx == 0 || !is_word_byte(h[idx - 1]);
        let right_ok = !need_end_boundary || end == h.len() || !is_word_byte(h[end]);
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn any_word_phrase(haystack_lower: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|phrase| contains_word_phrase(haystack_lower, phrase))
}

fn has_quoted_edit_critique(text_lower: &str) -> bool {
    let quotes: &[(char, char)] = &[('"', '"'), ('\u{201c}', '\u{201d}')];
    for &(open, close) in quotes {
        let mut rest = text_lower;
        while let Some(start) = rest.find(open) {
            let after_open = &rest[start + open.len_utf8()..];
            let Some(end) = after_open.find(close) else {
                break;
            };
            let quoted = &after_open[..end];
            let after_close = &after_open[end + close.len_utf8()..];
            if quoted.chars().count() >= 6 {
                let window = text::prefix(after_close, 100);
                if any_word_phrase(window, QUOTED_EDIT_VERBS) {
                    return true;
                }
            }
            rest = after_close;
        }
    }
    false
}

fn strip_leading_mode_command(raw: &str) -> &str {
    let trimmed = raw.trim();
    for cmd in ["/swarm", "/goal", "/plan", "/grill-me"] {
        if let Some(rest) = trimmed.get(..cmd.len()).filter(|prefix| prefix.eq_ignore_ascii_case(cmd)).and_then(|_| trimmed.get(cmd.len()..))
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return rest.trim_start();
        }
    }
    trimmed
}

fn is_bare_filler(stripped: &str) -> bool {
    let low = stripped.trim().trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '!' | '?' | ',')).to_lowercase();
    if low.is_empty() || BARE_FILLER.contains(&low.as_str()) {
        return true;
    }
    // `[image #1]` placeholder with nothing else
    if let Some(rest) = low.strip_prefix("[image #").and_then(|s| s.strip_suffix(']'))
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    false
}

fn starts_with_leading_negation(low: &str) -> bool {
    for prefix in ["no", "nope", "wait"] {
        if let Some(rest) = low.strip_prefix(prefix)
            && rest.starts_with(|c: char| c.is_whitespace() || matches!(c, ',' | '!' | '.'))
        {
            return true;
        }
    }
    false
}

/// Score a real human turn; `score == 0` means low-signal (ignored).
pub(crate) fn classify_human_turn(raw: &str) -> (u32, Vec<&'static str>) {
    let stripped = strip_leading_mode_command(raw);
    if stripped.is_empty() || is_bare_filler(stripped) {
        return (0, Vec::new());
    }
    // Score the leading portion so large pasted logs/specs do not inflate keyword matches.
    let head = text::prefix(stripped, 1_200);
    let low = head.to_lowercase();
    let mut categories = Vec::new();
    let mut score = 0u32;

    if any_word_phrase(&low, PUSHBACK_PHRASES) || starts_with_leading_negation(&low) {
        categories.push("pushback_critique");
        score += 2;
    }
    if any_word_phrase(&low, COPY_STYLE_PHRASES) || has_quoted_edit_critique(&low) {
        categories.push("copy_style_edit");
        score += 2;
    }
    if any_word_phrase(&low, SCOPE_CUT_PHRASES) {
        categories.push("scope_cut");
        score += 2;
    }
    if any_word_phrase(&low, DECISION_OVERRIDE_PHRASES) {
        categories.push("explicit_decision_override");
        score += 2;
    }
    if any_word_phrase(&low, WHY_PROBE_PHRASES) {
        categories.push("why_probe");
        score += 1;
    }

    if categories.is_empty() && head.contains('?') {
        let len = stripped.chars().count();
        if (12..=220).contains(&len) && any_word_phrase(&low, STEERING_QUESTION_WORDS) {
            categories.push("why_probe");
            score += 1;
        }
    }
    (score, categories)
}

fn contains_compaction_marker(low: &str) -> bool {
    COMPACTION_MARKERS.iter().any(|m| low.contains(m))
}

fn contains_swarm_marker(low: &str) -> bool {
    SWARM_OR_AGENT_MARKERS.iter().any(|m| low.contains(m))
}

fn is_control_slash_turn(low: &str) -> bool {
    if CONTROL_SLASH_CMDS.contains(&low) {
        return true;
    }
    let mut parts = low.split_whitespace();
    let Some(first) = parts.next() else {
        return true;
    };
    CONTROL_SLASH_CMDS.contains(&first) && parts.count() <= 1
}

fn is_compaction_or_control_turn(raw: &str) -> bool {
    let low = raw.trim().to_lowercase();
    low.is_empty() || contains_compaction_marker(&low) || contains_swarm_marker(&low) || is_control_slash_turn(&low)
}

fn is_non_human_first_turn(text: &str, total_user_turns: usize) -> bool {
    let low = text.trim().to_lowercase();
    if low.is_empty() || low == "say ok" || low == "ping" {
        return true;
    }
    if GHOST_AUTOMATED_PREFIXES.iter().any(|p| low.starts_with(p)) {
        return true;
    }
    if contains_swarm_marker(&low) || PROBE_MARKERS.iter().any(|m| low.contains(m)) {
        return true;
    }
    if total_user_turns <= 1
        && (low.contains("read-only audit") || low.contains("target path:") || low.starts_with("you are a ") || low.starts_with("you are an "))
    {
        return true;
    }
    false
}

fn is_automated_first_turn_only(text: &str) -> bool {
    let low = text.trim().to_lowercase();
    low.starts_with("you are ") || CRASH_HOOK_PREFIXES.iter().any(|p| low.starts_with(p))
}

fn is_attachment_line(line: &str) -> bool {
    let name = line
        .strip_prefix("![")
        .and_then(|rest| rest.split_once(']'))
        .and_then(|(_, rest)| rest.strip_prefix("(attachments/"))
        .and_then(|rest| rest.strip_suffix(')'));
    name.is_some_and(|n| !n.is_empty() && !n.contains(|ch: char| ch == ')' || ch == '\u{feff}' || ch.is_whitespace()))
}

fn strip_ghost_attachments(raw: &str) -> String {
    raw.lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !is_attachment_line(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn is_automated_ghost_turn(cleaned: &str) -> bool {
    let low = cleaned.trim().to_lowercase();
    low.is_empty()
        || GHOST_AUTOMATED_PREFIXES.iter().any(|p| low.starts_with(p))
        || contains_compaction_marker(&low)
        || PROBE_MARKERS.iter().any(|m| low.contains(m))
        || low == "say ok"
        || low == "ping"
}

fn ghost_assistant_text(parts: &[AssistantPart]) -> String {
    let joined = parts
        .iter()
        .filter_map(|part| match part {
            AssistantPart::Text { text } | AssistantPart::Change { text, .. } => {
                let t = text.trim();
                (!t.is_empty()).then_some(t)
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ");
    text::clean_line(&joined, MAX_ASSISTANT_CHARS)
}

// ── Source 1: Ghost's own conversation logs & archives ──────────────────

#[derive(Default)]
struct WorldMiner {
    clusters: HashMap<Vec<String>, (usize, usize)>,
    recoveries: HashMap<String, (usize, String, String)>,
    skill_runs: HashMap<String, (usize, usize)>,
}

fn command_from_args(args: &Value) -> Option<&str> {
    args.get("command")
        .or_else(|| args.get("CommandLine"))
        .or_else(|| args.get("cmd"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn first_command_binary(cmd: &str) -> Option<String> {
    for line in cmd.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        for tok in trimmed.split_whitespace() {
            if tok.contains('=') && !tok.starts_with('-') && !tok.starts_with('/') {
                continue;
            }
            let base = Path::new(tok.trim_matches(|c| matches!(c, '"' | '\'' | '(' | '{'))).file_name()?.to_str()?;
            let clean: String = base.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect();
            if !clean.is_empty() {
                return Some(clean);
            }
            break;
        }
    }
    None
}

fn invoked_world_skill(cmd: &str) -> Option<String> {
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    for win in tokens.windows(4) {
        if Path::new(win[0]).file_name().and_then(|s| s.to_str()) == Some("ghost") && win[1] == "world" && win[2] == "run" {
            let name = win[3].trim_matches(|c| matches!(c, '"' | '\'' | ';' | '&' | '|'));
            if crate::world::is_valid_skill_name(name) {
                return Some(name.to_string());
            }
        }
    }
    for tok in tokens {
        if let Some((_, rest)) = tok.split_once("world/skills/") {
            let name = rest.trim_matches(|c| matches!(c, '"' | '\'' | ';' | '&' | '|'));
            if crate::world::is_valid_skill_name(name) {
                return Some(name.to_string());
            }
        }
    }
    None
}

impl WorldMiner {
    fn observe_assistant_turn(&mut self, content: &[AssistantPart]) {
        let mut total_calls = 0usize;
        let mut bin_counts: HashMap<String, usize> = HashMap::new();
        let mut last_failed: HashMap<String, String> = HashMap::new();

        for part in content {
            let AssistantPart::ToolCall { arguments, failed, .. } = part else { continue };
            total_calls += 1;
            let Some(cmd) = command_from_args(arguments) else { continue };
            if let Some(skill) = invoked_world_skill(cmd) {
                let entry = self.skill_runs.entry(skill).or_default();
                entry.0 += 1;
                if *failed {
                    entry.1 += 1;
                }
            }
            let Some(bin) = first_command_binary(cmd) else { continue };
            if !TRIVIAL_BINS.contains(&bin.as_str()) {
                *bin_counts.entry(bin.clone()).or_default() += 1;
            }
            if *failed {
                last_failed.insert(bin, text::clean_line(cmd, 110));
            } else if let Some(failed_cmd) = last_failed.remove(&bin)
                && !TRIVIAL_BINS.contains(&bin.as_str())
            {
                let recovered = text::clean_line(cmd, 110);
                self.recoveries
                    .entry(bin)
                    .and_modify(|(c, f, r)| {
                        *c += 1;
                        *f = failed_cmd.clone();
                        *r = recovered.clone();
                    })
                    .or_insert((1, failed_cmd, recovered));
            }
        }

        if total_calls >= HEAVY_TURN_MIN_CALLS && !bin_counts.is_empty() {
            let mut ranked: Vec<(String, usize)> = bin_counts.into_iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let mut sig: Vec<String> = ranked.into_iter().take(4).map(|(b, _)| b).collect();
            sig.sort();
            self.clusters
                .entry(sig)
                .and_modify(|(turns, max_calls)| {
                    *turns += 1;
                    *max_calls = (*max_calls).max(total_calls);
                })
                .or_insert((1, total_calls));
        }
    }

    fn finish(self, world_dir: &Path, now_ms: i64, turns_examined: usize) -> WorldSignals {
        let mut skill_candidates: Vec<SkillCandidate> = self
            .clusters
            .into_iter()
            .filter_map(|(tools, (turns, max_calls))| (turns >= 2 || max_calls >= 25).then_some(SkillCandidate { tools, turns, max_calls }))
            .collect();
        skill_candidates.sort_by(|a, b| b.turns.cmp(&a.turns).then_with(|| b.max_calls.cmp(&a.max_calls)).then_with(|| a.tools.cmp(&b.tools)));
        skill_candidates.truncate(5);

        let mut map_fixes: Vec<MapFix> = self
            .recoveries
            .into_iter()
            .map(|(binary, (count, failed_cmd, recovered_cmd))| MapFix { binary, count, failed_cmd, recovered_cmd })
            .collect();
        map_fixes.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.binary.cmp(&b.binary)));
        map_fixes.truncate(8);

        let mut failing_skills = Vec::new();
        let mut stale_skills = Vec::new();
        if let Ok(skills) = crate::world::list_skills(world_dir) {
            for skill in skills {
                if let Some(&(runs, failures)) = self.skill_runs.get(&skill.name) {
                    if failures > 0 {
                        failing_skills.push(FailingSkill { name: skill.name, runs, failures });
                    }
                } else if turns_examined >= 10
                    && let Ok(meta) = std::fs::metadata(&skill.path)
                    && now_ms.saturating_sub(file_mtime_ns_and_ms(&meta).1) >= STALE_SKILL_AGE_MS
                {
                    stale_skills.push(skill.name);
                }
            }
        }
        failing_skills.sort_by(|a, b| b.failures.cmp(&a.failures).then_with(|| a.name.cmp(&b.name)));
        stale_skills.sort();

        WorldSignals { skill_candidates, map_fixes, failing_skills, stale_skills }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_ghost_log_file(
    path: &Path,
    session_id: &str,
    since_ms: i64,
    cursor_entry: Option<&FileCursor>,
    use_cursor_offset: bool,
    signals: &mut Vec<Signal>,
    stats: &mut GhostSourceStats,
    world: &mut WorldMiner,
) -> Option<FileCursor> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len();
    let (mtime_ns, mtime_ms) = file_mtime_ns_and_ms(&meta);

    if mtime_ms < since_ms.saturating_sub(MTIME_SLACK_MS) {
        return cursor_entry.cloned();
    }
    if use_cursor_offset
        && let Some(entry) = cursor_entry
        && entry.matches(mtime_ns, size)
    {
        return Some(entry.clone());
    }

    let min_offset = if use_cursor_offset { cursor_entry.map(|c| c.offset).filter(|&off| off > 0 && off <= size) } else { None };
    let file = File::open(path).ok()?;
    stats.files_scanned += 1;

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf = Vec::new();
    let mut offset = 0u64;
    let mut lane_assistant: HashMap<String, String> = HashMap::new();

    loop {
        buf.clear();
        let line_start = offset;
        let Ok(read) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if read == 0 {
            break;
        }
        offset += read as u64;
        let line = buf.strip_suffix(b"\n").unwrap_or(&buf);
        let Some(entry) = parse_entry(line) else {
            continue;
        };
        match entry {
            LogEntry::Assistant { at, content, lane, .. } => {
                let lane_key = lane.unwrap_or_else(|| crate::lanes::PRIMARY_LANE.to_string());
                let rendered = ghost_assistant_text(&content);
                if !rendered.is_empty() {
                    lane_assistant.insert(lane_key, rendered);
                }
                let in_window = match min_offset {
                    Some(floor_off) => line_start >= floor_off,
                    None => clock::parse_rfc3339(&at).is_none_or(|ts| ts >= since_ms),
                };
                if in_window {
                    world.observe_assistant_turn(&content);
                }
            }
            LogEntry::User { at, text: raw_text, origin, lane } => {
                if matches!(origin, Some(Origin::Inbox)) {
                    continue;
                }
                if let Some(floor_off) = min_offset {
                    if line_start < floor_off {
                        continue;
                    }
                } else if let Some(ts) = clock::parse_rfc3339(&at)
                    && ts < since_ms
                {
                    continue;
                }
                let cleaned = strip_ghost_attachments(&raw_text);
                if is_automated_ghost_turn(&cleaned) || is_compaction_or_control_turn(&cleaned) {
                    continue;
                }
                stats.turns_examined += 1;
                let (score, categories) = classify_human_turn(&cleaned);
                if score == 0 {
                    continue;
                }
                let lane_key = lane.unwrap_or_else(|| crate::lanes::PRIMARY_LANE.to_string());
                let prior_assistant = lane_assistant.get(&lane_key).cloned().unwrap_or_default();
                let ts_ms = clock::parse_rfc3339(&at).unwrap_or(0);
                let timestamp = if ts_ms > 0 { clock::iso(ts_ms) } else { at };
                stats.signals += 1;
                signals.push(Signal {
                    source: "ghost",
                    session_id: session_id.to_string(),
                    timestamp,
                    ts_ms,
                    score,
                    categories,
                    user_text: text::clean_line(&cleaned, MAX_USER_TEXT_CHARS),
                    prior_assistant,
                });
            }
            LogEntry::Conversation { .. } | LogEntry::Command { .. } => {}
        }
    }

    let last_assistant = lane_assistant.remove(crate::lanes::PRIMARY_LANE).unwrap_or_default();
    Some(FileCursor { mtime_ns, size, offset, is_human: true, last_assistant })
}

#[allow(clippy::too_many_arguments)]
fn scan_ghost_conversations(
    ghost_data_dir: &Path,
    since_ms: i64,
    cursor_files: &BTreeMap<String, FileCursor>,
    new_cursor_files: &mut BTreeMap<String, FileCursor>,
    use_cursor_offset: bool,
    signals: &mut Vec<Signal>,
    stats: &mut GhostSourceStats,
    world: &mut WorldMiner,
) {
    let live_path = ghost_data_dir.join("conversation").join(LOG_FILENAME);
    let live_key = live_path.display().to_string();
    if let Some(state) = scan_ghost_log_file(&live_path, "current", since_ms, cursor_files.get(&live_key), use_cursor_offset, signals, stats, world) {
        new_cursor_files.insert(live_key, state);
    }

    let archive_dir = ghost_data_dir.join("archive");
    if let Ok(ids) = list_archived_session_ids(&archive_dir) {
        for id in ids {
            let path = archive_session_path(&archive_dir, &id);
            let key = path.display().to_string();
            if let Some(state) = scan_ghost_log_file(&path, &id, since_ms, cursor_files.get(&key), use_cursor_offset, signals, stats, world) {
                new_cursor_files.insert(key, state);
            }
        }
    }
}

// ── Source 2: Ghost decisions.jsonl ─────────────────────────────────────

fn scan_ghost_decisions(path: &Path, since_ms: i64) -> (usize, Vec<RepeatedDecision>) {
    let Ok(Some(raw)) = read_state_text(path) else {
        return (0, Vec::new());
    };
    let mut new_count = 0usize;
    let mut counts: HashMap<(String, String), (usize, RepeatedDecision)> = HashMap::new();

    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if obj.get("cancelled").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let ts_ms = obj.get("at").and_then(parse_timestamp_value);
        if let Some(ts) = ts_ms
            && ts < since_ms
        {
            continue;
        }
        new_count += 1;
        let question = obj.get("question").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let picked: Vec<String> = obj
            .get("picked")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect())
            .unwrap_or_default();
        let other = obj.get("other").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        if question.is_empty() || (picked.is_empty() && other.is_none()) {
            continue;
        }
        let mut choice_label = picked.join(", ");
        if let Some(ref o) = other {
            if choice_label.is_empty() {
                choice_label = o.clone();
            } else {
                choice_label.push_str(&format!(" ({o})"));
            }
        }
        let q_norm = normalize_rule(question);
        let c_norm = normalize_rule(&choice_label);
        if q_norm.is_empty() || c_norm.is_empty() {
            continue;
        }
        let eff_ts = ts_ms.unwrap_or(0);
        let at_iso = if eff_ts > 0 { clock::iso(eff_ts) } else { obj.get("at").and_then(Value::as_str).unwrap_or("").to_string() };
        let key = (q_norm, c_norm);
        counts
            .entry(key)
            .and_modify(|(count, sample)| {
                *count += 1;
                if eff_ts >= sample.last_ts_ms {
                    sample.last_ts_ms = eff_ts;
                    sample.last_at = at_iso.clone();
                }
            })
            .or_insert_with(|| {
                (
                    1,
                    RepeatedDecision {
                        question: text::clean_line(question, MAX_DECISION_TEXT_CHARS),
                        picked,
                        other: other.map(|o| text::clean_line(&o, MAX_DECISION_TEXT_CHARS)),
                        count: 1,
                        last_at: at_iso,
                        last_ts_ms: eff_ts,
                    },
                )
            });
    }

    let mut repeated: Vec<RepeatedDecision> = counts
        .into_values()
        .filter_map(|(count, mut sample)| {
            if count >= REPEAT_DECISION_MIN {
                sample.count = count;
                Some(sample)
            } else {
                None
            }
        })
        .collect();
    repeated.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| b.last_ts_ms.cmp(&a.last_ts_ms)).then_with(|| a.question.cmp(&b.question)));
    (new_count, repeated)
}

// ── Source 3: Override counts (Ghost lanes_audit + For you decision_audit) ──

fn scan_ghost_lanes_audit(path: &Path, overrides_path: &Path, since_ms: i64) -> Result<(usize, usize), String> {
    let raw_audit = read_state_text(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let raw_overrides = read_state_text(overrides_path).map_err(|e| format!("cannot read {}: {e}", overrides_path.display()))?;
    if raw_audit.is_none() && raw_overrides.is_none() {
        return Ok((0, 0));
    }
    let mut total = 0usize;
    let mut overrides = 0usize;
    let mut seen_ids = HashSet::new();
    let mut count_line = |line: &str, count_in_total: bool| {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if count_in_total {
            total += 1;
        }
        let id = obj.get("id").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let need_lane = obj.get("need_lane").and_then(Value::as_bool).unwrap_or(true);
        let need_route = obj.get("need_route").and_then(Value::as_bool).unwrap_or(true);
        let has_outcome = obj.get("outcome").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
        if !(need_lane || need_route) || !has_outcome {
            return;
        }
        if !id.is_empty() && !seen_ids.insert(id.to_string()) {
            return;
        }
        let eff_ts = obj
            .get("outcome_at")
            .or_else(|| obj.get("outcomeAt"))
            .and_then(parse_timestamp_value)
            .or_else(|| obj.get("at").and_then(parse_timestamp_value));
        if let Some(ts) = eff_ts
            && ts < since_ms
        {
            return;
        }
        overrides += 1;
    };
    if let Some(ref raw) = raw_audit {
        for line in raw.lines() {
            count_line(line, true);
        }
    }
    if let Some(ref raw) = raw_overrides {
        for line in raw.lines() {
            count_line(line, false);
        }
    }
    Ok((total, overrides))
}

fn is_for_you_override(obj: &Map<String, Value>) -> bool {
    let Some(outcome) = obj.get("outcome").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    if matches!(outcome, "undone" | "snoozed" | "handled" | "ask_ghost" | "auto_done" | "urgent" | "not_urgent") || outcome.starts_with("manual_") {
        return true;
    }
    obj.get("kept").and_then(Value::as_bool) == Some(true) && outcome != "done"
}

fn scan_for_you_audit(data_dir: &Path, since_ms: i64) -> Result<(usize, usize), String> {
    let db_path = data_dir.join(FOR_YOU_STATE_SQLITE_FILENAME);
    if !db_path.is_file() {
        // No data at all: For you is not used here. Data without the database is an older for-you's.
        let used = std::fs::read_dir(data_dir).is_ok_and(|mut entries| entries.next().is_some());
        return if used { Err(format!("{} is missing", db_path.display())) } else { Ok((0, 0)) };
    }
    let rows = crate::archive_index::query_readonly_text_column(&db_path, "SELECT json FROM decision_audit ORDER BY seq ASC")
        .map_err(|e| format!("cannot read {}: {e}", db_path.display()))?;

    let mut total = 0usize;
    let mut overrides = 0usize;
    let mut seen_fps = HashSet::new();
    for line in &rows {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        total += 1;
        if !is_for_you_override(&obj) {
            continue;
        }
        if let Some(fp) = obj.get("fingerprint").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            seen_fps.insert(fp.to_string());
        }
        let eff_ts = obj
            .get("outcomeAt")
            .or_else(|| obj.get("outcome_at"))
            .and_then(parse_timestamp_value)
            .or_else(|| obj.get("scoredAt").or_else(|| obj.get("scored_at")).and_then(parse_timestamp_value));
        if let Some(ts) = eff_ts
            && ts < since_ms
        {
            continue;
        }
        overrides += 1;
    }

    if let Ok(cols) = crate::archive_index::sqlite_table_columns(&db_path, "decision_overrides")
        && !cols.is_empty()
        && cols.iter().any(|c| c.eq_ignore_ascii_case("fingerprint"))
        && cols.iter().any(|c| c.eq_ignore_ascii_case("outcome"))
    {
        let has_at = cols.iter().any(|c| c.eq_ignore_ascii_case("at"));
        let sql = if has_at {
            "SELECT fingerprint, outcome, CAST(at AS TEXT) FROM decision_overrides"
        } else {
            "SELECT fingerprint, outcome, NULL FROM decision_overrides"
        };
        if let Ok(ov_rows) = crate::archive_index::query_readonly_rows(&db_path, sql, 3) {
            for r in ov_rows {
                let fp = r.first().and_then(Option::as_deref).unwrap_or("").trim();
                let outcome = r.get(1).and_then(Option::as_deref).unwrap_or("").trim();
                if fp.is_empty() || outcome.is_empty() || !seen_fps.insert(fp.to_string()) {
                    continue;
                }
                if let Some(ts_str) = r.get(2).and_then(Option::as_deref)
                    && let Some(ts) = parse_timestamp_value(&Value::String(ts_str.to_string()))
                    && ts < since_ms
                {
                    continue;
                }
                overrides += 1;
            }
        }
    }

    Ok((total, overrides))
}

// ── Shared coding-agent file prep & signal emission ─────────────────────

enum AgentFilePrep {
    Skip(Option<FileCursor>),
    Scan { file: File, size: u64, mtime_ns: i64, seek_offset: u64, known_human: Option<bool>, prior_assistant: String },
}

fn prepare_agent_file(
    path: &Path,
    since_ms: i64,
    cursor_entry: Option<&FileCursor>,
    use_cursor_offset: bool,
    stats: &mut AgentSourceStats,
) -> AgentFilePrep {
    let Ok(meta) = std::fs::metadata(path) else {
        return AgentFilePrep::Skip(None);
    };
    let size = meta.len();
    let (mtime_ns, mtime_ms) = file_mtime_ns_and_ms(&meta);

    if mtime_ms < since_ms.saturating_sub(MTIME_SLACK_MS) {
        return AgentFilePrep::Skip(cursor_entry.cloned());
    }
    if use_cursor_offset
        && let Some(entry) = cursor_entry
        && entry.matches(mtime_ns, size)
    {
        return AgentFilePrep::Skip(Some(entry.clone()));
    }

    let mut seek_offset = 0u64;
    let mut known_human = None;
    let mut prior_assistant = String::new();
    if use_cursor_offset
        && let Some(entry) = cursor_entry
        && entry.offset > 0
        && entry.offset <= size
    {
        if !entry.is_human {
            stats.sessions_filtered += 1;
            return AgentFilePrep::Skip(Some(FileCursor { mtime_ns, size, offset: size, is_human: false, last_assistant: String::new() }));
        }
        seek_offset = entry.offset;
        known_human = Some(true);
        prior_assistant = entry.last_assistant.clone();
    }

    let Ok(mut file) = File::open(path) else {
        return AgentFilePrep::Skip(None);
    };
    if seek_offset > 0 && file.seek(SeekFrom::Start(seek_offset)).is_err() {
        return AgentFilePrep::Skip(cursor_entry.cloned());
    }
    stats.files_scanned += 1;
    AgentFilePrep::Scan { file, size, mtime_ns, seek_offset, known_human, prior_assistant }
}

struct AgentTurn<A> {
    body: String,
    ts_ms: Option<i64>,
    raw_ts: String,
    prior: A,
}

#[allow(clippy::too_many_arguments)]
fn finish_agent_turns<A>(
    source: &'static str,
    session_id: &str,
    since_ms: i64,
    mtime_ns: i64,
    size: u64,
    offset: u64,
    seek_offset: u64,
    known_human: Option<bool>,
    last_assistant: String,
    mut decoded: Vec<AgentTurn<A>>,
    mut extract_prior: impl FnMut(A) -> String,
    signals: &mut Vec<Signal>,
    stats: &mut AgentSourceStats,
) -> Option<FileCursor> {
    if decoded.is_empty() {
        let is_human = known_human.unwrap_or(false);
        if is_human {
            stats.sessions_kept += 1;
        } else {
            stats.sessions_filtered += 1;
        }
        return Some(FileCursor { mtime_ns, size, offset, is_human, last_assistant });
    }

    if known_human.is_none() {
        let first_body = &decoded[0].body;
        if is_non_human_first_turn(first_body, decoded.len()) {
            stats.sessions_filtered += 1;
            return Some(FileCursor { mtime_ns, size, offset, is_human: false, last_assistant });
        }
        if is_automated_first_turn_only(first_body) {
            decoded.remove(0);
            if decoded.is_empty() {
                stats.sessions_filtered += 1;
                return Some(FileCursor { mtime_ns, size, offset, is_human: true, last_assistant });
            }
        }
    }

    stats.sessions_kept += 1;
    let apply_since = seek_offset == 0;
    for turn in decoded {
        if apply_since
            && let Some(ts) = turn.ts_ms
            && ts < since_ms
        {
            continue;
        }
        stats.turns_examined += 1;
        let (score, categories) = classify_human_turn(&turn.body);
        if score == 0 {
            continue;
        }
        let prior_assistant = extract_prior(turn.prior);
        let ts_ms = turn.ts_ms.unwrap_or(0);
        let timestamp = if ts_ms > 0 { clock::iso(ts_ms) } else { turn.raw_ts };
        stats.signals += 1;
        signals.push(Signal {
            source,
            session_id: session_id.to_string(),
            timestamp,
            ts_ms,
            score,
            categories,
            user_text: text::clean_line(&turn.body, MAX_USER_TEXT_CHARS),
            prior_assistant,
        });
    }

    Some(FileCursor { mtime_ns, size, offset, is_human: true, last_assistant })
}

// ── Source 4a: Antigravity CLI transcripts ──────────────────────────────

fn strip_agy_wrapper(content: &str) -> &str {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    if let Some(start) = content.find(OPEN) {
        let after = &content[start + OPEN.len()..];
        if let Some(end) = after.find(CLOSE) {
            return after[..end].trim();
        }
    }
    content.trim()
}

fn extract_agy_assistant(raw_line: &[u8]) -> String {
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(raw_line) else {
        return String::new();
    };
    let Some(content) = obj.get("content").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    text::clean_line(content, MAX_ASSISTANT_CHARS)
}

fn discover_agy_files(agy_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(agy_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let Some(sid) = entry.file_name().to_str().map(str::to_string) else { continue };
        let transcript = entry.path().join(".system_generated").join("logs").join("transcript.jsonl");
        if transcript.is_file() {
            found.push((sid, transcript));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

fn scan_agy_file(
    path: &Path,
    session_id: &str,
    since_ms: i64,
    cursor_entry: Option<&FileCursor>,
    use_cursor_offset: bool,
    signals: &mut Vec<Signal>,
    stats: &mut AgentSourceStats,
) -> Option<FileCursor> {
    let (file, size, mtime_ns, seek_offset, known_human, prior_fallback) =
        match prepare_agent_file(path, since_ms, cursor_entry, use_cursor_offset, stats) {
            AgentFilePrep::Skip(c) => return c,
            AgentFilePrep::Scan { file, size, mtime_ns, seek_offset, known_human, prior_assistant } => {
                (file, size, mtime_ns, seek_offset, known_human, prior_assistant)
            }
        };

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf = Vec::new();
    let mut offset = seek_offset;
    let mut last_assistant_raw: Option<Vec<u8>> = None;
    let mut current_fallback = prior_fallback.clone();
    let mut decoded: Vec<AgentTurn<(Option<Vec<u8>>, String)>> = Vec::new();
    let mut seen_any_user_input = false;

    loop {
        buf.clear();
        let Ok(read) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if read == 0 {
            break;
        }
        offset += read as u64;

        // Swarm workers begin with a SYSTEM_MESSAGE delivering their board assignment before any USER_INPUT.
        if known_human.is_none() && !seen_any_user_input && contains_bytes(&buf, b"\"SYSTEM_MESSAGE\"") {
            let lossy = String::from_utf8_lossy(&buf).to_lowercase();
            if contains_swarm_marker(&lossy) {
                stats.sessions_filtered += 1;
                return Some(FileCursor { mtime_ns, size, offset: size, is_human: false, last_assistant: String::new() });
            }
        }

        if contains_bytes(&buf, b"\"USER_INPUT\"") {
            let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&buf) else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) != Some("USER_INPUT") {
                continue;
            }
            let src_ok = match obj.get("source") {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s == "USER_EXPLICIT",
                _ => false,
            };
            if !src_ok {
                continue;
            }
            seen_any_user_input = true;
            let raw_content = obj.get("content").and_then(Value::as_str).unwrap_or("");
            let low_raw = raw_content.to_lowercase();
            if contains_compaction_marker(&low_raw) || contains_swarm_marker(&low_raw) {
                continue;
            }
            let body = strip_agy_wrapper(raw_content).to_string();
            if body.is_empty() || is_compaction_or_control_turn(&body) {
                continue;
            }
            let ts_val = obj.get("created_at").or_else(|| obj.get("timestamp"));
            decoded.push(AgentTurn {
                body,
                ts_ms: ts_val.and_then(parse_timestamp_value),
                raw_ts: ts_val.and_then(Value::as_str).unwrap_or("").to_string(),
                prior: (last_assistant_raw.clone(), current_fallback.clone()),
            });
        } else if contains_bytes(&buf, b"\"PLANNER_RESPONSE\"")
            && contains_bytes(&buf, b"\"content\"")
            && !contains_bytes(&buf, b"\"content\":\"\"")
            && !contains_bytes(&buf, b"\"content\": \"\"")
        {
            last_assistant_raw = Some(buf.clone());
            current_fallback.clear();
        }
    }

    let last_assistant = last_assistant_raw.as_deref().map(extract_agy_assistant).unwrap_or(prior_fallback);
    finish_agent_turns(
        "agy",
        session_id,
        since_ms,
        mtime_ns,
        size,
        offset,
        seek_offset,
        known_human,
        last_assistant,
        decoded,
        |(raw, fb)| raw.as_deref().map(extract_agy_assistant).unwrap_or(fb),
        signals,
        stats,
    )
}

// ── Source 4b: Claude Code transcripts ──────────────────────────────────

fn extract_tag_inner<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let low = text.to_lowercase();
    let start = low.find(open)?;
    let body_start = start + open.len();
    let rel_end = low[body_start..].find(close)?;
    Some(&text[body_start..body_start + rel_end])
}

fn clean_claude_user_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_lowercase();
    if CLAUDE_SYSTEM_PREFIXES.iter().any(|p| low.starts_with(p)) {
        return None;
    }
    if contains_compaction_marker(&low) || contains_swarm_marker(&low) {
        return None;
    }
    if let Some(cmd) = extract_tag_inner(trimmed, "<command-name>", "</command-name>") {
        let cmd_low = cmd.trim().to_lowercase();
        if CONTROL_SLASH_CMDS.contains(&cmd_low.as_str()) {
            return None;
        }
        let args = extract_tag_inner(trimmed, "<command-args>", "</command-args>").map(str::trim).unwrap_or("");
        return (!args.is_empty()).then(|| args.to_string());
    }
    Some(trimmed.to_string())
}

fn extract_claude_assistant(raw_lines: &[Vec<u8>]) -> String {
    for raw_line in raw_lines.iter().rev() {
        let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(raw_line) else {
            continue;
        };
        let Some(content) = obj.get("message").and_then(|m| m.get("content")) else {
            continue;
        };
        match content {
            Value::String(s) if !s.trim().is_empty() => return text::clean_line(s, MAX_ASSISTANT_CHARS),
            Value::Array(items) => {
                let joined = items
                    .iter()
                    .filter_map(|item| {
                        let o = item.as_object()?;
                        (o.get("type").and_then(Value::as_str) == Some("text"))
                            .then(|| o.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
                            .flatten()
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                if !joined.is_empty() {
                    return text::clean_line(&joined, MAX_ASSISTANT_CHARS);
                }
            }
            _ => {}
        }
    }
    String::new()
}

fn walk_jsonl_files(dir: &Path, skip_dir: &dyn Fn(&str) -> bool, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue };
        if ft.is_dir() {
            if !skip_dir(name_str) {
                walk_jsonl_files(&entry.path(), skip_dir, out);
            }
        } else if ft.is_file()
            && let Some(stem) = name_str.strip_suffix(".jsonl")
        {
            out.push((stem.to_string(), entry.path()));
        }
    }
}

fn discover_claude_files(claude_dir: &Path) -> Vec<(String, PathBuf)> {
    if !claude_dir.is_dir() {
        return Vec::new();
    }
    let mut found = Vec::new();
    walk_jsonl_files(claude_dir, &|name| name == "subagents" || name.starts_with("-tmp-") || name.contains("ghost-canary"), &mut found);
    found.sort_by(|a, b| a.1.cmp(&b.1));
    found
}

fn scan_claude_file(
    path: &Path,
    session_id: &str,
    since_ms: i64,
    cursor_entry: Option<&FileCursor>,
    use_cursor_offset: bool,
    signals: &mut Vec<Signal>,
    stats: &mut AgentSourceStats,
) -> Option<FileCursor> {
    let (file, size, mtime_ns, seek_offset, known_human, prior_fallback) =
        match prepare_agent_file(path, since_ms, cursor_entry, use_cursor_offset, stats) {
            AgentFilePrep::Skip(c) => return c,
            AgentFilePrep::Scan { file, size, mtime_ns, seek_offset, known_human, prior_assistant } => {
                (file, size, mtime_ns, seek_offset, known_human, prior_assistant)
            }
        };

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf = Vec::new();
    let mut offset = seek_offset;
    let mut recent_assistants: Vec<Vec<u8>> = Vec::new();
    let mut current_fallback = prior_fallback.clone();
    let mut decoded: Vec<AgentTurn<(Vec<Vec<u8>>, String)>> = Vec::new();
    let mut seen_cli_entrypoint = false;

    loop {
        buf.clear();
        let Ok(read) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if read == 0 {
            break;
        }
        offset += read as u64;

        if known_human.is_none() && !seen_cli_entrypoint && contains_bytes(&buf, b"\"entrypoint\"") {
            if contains_bytes(&buf, b"\"entrypoint\":\"sdk-cli\"") || contains_bytes(&buf, b"\"entrypoint\": \"sdk-cli\"") {
                stats.sessions_filtered += 1;
                return Some(FileCursor { mtime_ns, size, offset: size, is_human: false, last_assistant: String::new() });
            }
            if contains_bytes(&buf, b"\"entrypoint\":\"cli\"") || contains_bytes(&buf, b"\"entrypoint\": \"cli\"") {
                seen_cli_entrypoint = true;
            }
        }

        if contains_bytes(&buf, b"\"type\":\"user\"") || contains_bytes(&buf, b"\"type\": \"user\"") {
            if contains_bytes(&buf, b"\"tool_result\"")
                || contains_bytes(&buf, b"\"isMeta\":true")
                || contains_bytes(&buf, b"\"isMeta\": true")
                || contains_bytes(&buf, b"\"isSidechain\":true")
                || contains_bytes(&buf, b"\"isSidechain\": true")
                || contains_bytes(&buf, b"\"isCompactSummary\":true")
                || contains_bytes(&buf, b"\"isCompactSummary\": true")
                || contains_bytes(&buf, b"<task-notification>")
            {
                continue;
            }
            let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&buf) else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) != Some("user") {
                continue;
            }
            if obj.get("isMeta").and_then(Value::as_bool) == Some(true)
                || obj.get("isSidechain").and_then(Value::as_bool) == Some(true)
                || obj.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            if let Some(ep) = obj.get("entrypoint").and_then(Value::as_str)
                && ep != "cli"
            {
                stats.sessions_filtered += 1;
                return Some(FileCursor { mtime_ns, size, offset: size, is_human: false, last_assistant: String::new() });
            }
            let content = obj.get("message").and_then(|m| m.get("content")).or_else(|| obj.get("message"));
            let raw_text = match content {
                Some(Value::String(s)) => s.trim().to_string(),
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(|item| {
                        let o = item.as_object()?;
                        (o.get("type").and_then(Value::as_str) == Some("text")).then(|| o.get("text").and_then(Value::as_str)).flatten()
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_string(),
                _ => String::new(),
            };
            let Some(cleaned) = clean_claude_user_text(&raw_text) else {
                continue;
            };
            if is_compaction_or_control_turn(&cleaned) {
                continue;
            }
            let ts_val = obj.get("timestamp");
            decoded.push(AgentTurn {
                body: cleaned,
                ts_ms: ts_val.and_then(parse_timestamp_value),
                raw_ts: ts_val.and_then(Value::as_str).unwrap_or("").to_string(),
                prior: (recent_assistants.clone(), current_fallback.clone()),
            });
        } else if (contains_bytes(&buf, b"\"type\":\"assistant\"") || contains_bytes(&buf, b"\"type\": \"assistant\""))
            && (contains_bytes(&buf, b"\"type\":\"text\"") || contains_bytes(&buf, b"\"type\": \"text\""))
            && !contains_bytes(&buf, b"\"isSidechain\":true")
            && !contains_bytes(&buf, b"\"isSidechain\": true")
        {
            recent_assistants.push(buf.clone());
            if recent_assistants.len() > 3 {
                recent_assistants.remove(0);
            }
            current_fallback.clear();
        }
    }

    let last_assistant = if recent_assistants.is_empty() { prior_fallback } else { extract_claude_assistant(&recent_assistants) };
    finish_agent_turns(
        "claude",
        session_id,
        since_ms,
        mtime_ns,
        size,
        offset,
        seek_offset,
        known_human,
        last_assistant,
        decoded,
        |(lines, fb)| if lines.is_empty() { fb } else { extract_claude_assistant(&lines) },
        signals,
        stats,
    )
}

// ── Source 4c: Codex sessions ───────────────────────────────────────────

fn discover_codex_files(codex_dir: &Path) -> Vec<(String, PathBuf)> {
    if !codex_dir.is_dir() {
        return Vec::new();
    }
    let mut found = Vec::new();
    walk_jsonl_files(codex_dir, &|_| false, &mut found);
    found.sort_by(|a, b| a.1.cmp(&b.1));
    found
}

fn is_non_human_codex_meta(payload: &Map<String, Value>) -> bool {
    if let Some(orig) = payload.get("originator").and_then(Value::as_str) {
        let low = orig.trim().to_lowercase();
        if matches!(low.as_str(), "ghost" | "probe" | "codex_exec")
            || low.contains("worker")
            || low.contains("cron")
            || low.contains("subagent")
            || low.contains("probe")
        {
            return true;
        }
    }
    if let Some(source) = payload.get("source") {
        match source {
            Value::String(s) => {
                let low = s.trim().to_lowercase();
                if matches!(low.as_str(), "exec" | "subagent") || low.contains("worker") || low.contains("cron") {
                    return true;
                }
            }
            // Codex encodes subagent origins as objects (`{"subagent": ...}`).
            Value::Object(_) => return true,
            _ => {}
        }
    }
    if let Some(cwd) = payload.get("cwd").and_then(Value::as_str)
        && (cwd.starts_with("/tmp/") || cwd == "/tmp")
    {
        return true;
    }
    false
}

fn is_codex_injected_part(raw: &str) -> bool {
    let low = raw.trim_start().to_lowercase();
    low.is_empty() || CODEX_INJECTED_PREFIXES.iter().any(|p| low.starts_with(p))
}

fn extract_codex_message_parts(content: &Value, is_user: bool) -> String {
    let Some(items) = content.as_array() else {
        return content.as_str().map(str::trim).filter(|s| !is_user || !is_codex_injected_part(s)).unwrap_or("").to_string();
    };
    let mut parts = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else { continue };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let ok = if is_user { matches!(kind, "input_text" | "text") } else { matches!(kind, "output_text" | "text") };
        if !ok {
            continue;
        }
        let Some(tx) = obj.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if is_user && is_codex_injected_part(tx) {
            continue;
        }
        parts.push(tx);
    }
    parts.join("\n")
}

fn extract_codex_assistant(raw_line: &[u8]) -> String {
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(raw_line) else {
        return String::new();
    };
    let Some(content) = obj.get("payload").and_then(|p| p.get("content")) else {
        return String::new();
    };
    let joined = extract_codex_message_parts(content, false);
    if joined.is_empty() { String::new() } else { text::clean_line(&joined, MAX_ASSISTANT_CHARS) }
}

fn scan_codex_file(
    path: &Path,
    session_id: &str,
    since_ms: i64,
    cursor_entry: Option<&FileCursor>,
    use_cursor_offset: bool,
    signals: &mut Vec<Signal>,
    stats: &mut AgentSourceStats,
) -> Option<FileCursor> {
    let (file, size, mtime_ns, seek_offset, known_human, prior_fallback) =
        match prepare_agent_file(path, since_ms, cursor_entry, use_cursor_offset, stats) {
            AgentFilePrep::Skip(c) => return c,
            AgentFilePrep::Scan { file, size, mtime_ns, seek_offset, known_human, prior_assistant } => {
                (file, size, mtime_ns, seek_offset, known_human, prior_assistant)
            }
        };

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf = Vec::new();
    let mut offset = seek_offset;
    let mut last_assistant_raw: Option<Vec<u8>> = None;
    let mut current_fallback = prior_fallback.clone();
    let mut decoded: Vec<AgentTurn<(Option<Vec<u8>>, String)>> = Vec::new();

    loop {
        buf.clear();
        let Ok(read) = reader.read_until(b'\n', &mut buf) else {
            break;
        };
        if read == 0 {
            break;
        }
        offset += read as u64;

        if known_human.is_none() && contains_bytes(&buf, b"\"session_meta\"") {
            if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&buf)
                && obj.get("type").and_then(Value::as_str) == Some("session_meta")
                && let Some(payload) = obj.get("payload").and_then(Value::as_object)
                && is_non_human_codex_meta(payload)
            {
                stats.sessions_filtered += 1;
                return Some(FileCursor { mtime_ns, size, offset: size, is_human: false, last_assistant: String::new() });
            }
            continue;
        }

        if !contains_bytes(&buf, b"\"response_item\"") || !contains_bytes(&buf, b"\"message\"") {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&buf) else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("response_item") {
            continue;
        }
        let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if payload.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        match payload.get("role").and_then(Value::as_str) {
            Some("user") => {
                let Some(content) = payload.get("content") else { continue };
                let body = extract_codex_message_parts(content, true);
                if body.is_empty() || is_compaction_or_control_turn(&body) {
                    continue;
                }
                let ts_val = obj.get("timestamp");
                decoded.push(AgentTurn {
                    body,
                    ts_ms: ts_val.and_then(parse_timestamp_value),
                    raw_ts: ts_val.and_then(Value::as_str).unwrap_or("").to_string(),
                    prior: (last_assistant_raw.clone(), current_fallback.clone()),
                });
            }
            Some("assistant") if payload.get("content").is_some_and(|c| !extract_codex_message_parts(c, false).is_empty()) => {
                last_assistant_raw = Some(buf.clone());
                current_fallback.clear();
            }
            _ => {}
        }
    }

    let last_assistant = last_assistant_raw.as_deref().map(extract_codex_assistant).unwrap_or(prior_fallback);
    finish_agent_turns(
        "codex",
        session_id,
        since_ms,
        mtime_ns,
        size,
        offset,
        seek_offset,
        known_human,
        last_assistant,
        decoded,
        |(raw, fb)| raw.as_deref().map(extract_codex_assistant).unwrap_or(fb),
        signals,
        stats,
    )
}

// ── Top-level entry point ───────────────────────────────────────────────

pub fn run_learn(paths: &LearnPaths, options: &LearnOptions) -> Result<LearnReport, String> {
    let started = Instant::now();
    let cursor_path = paths.cursor_file();
    let cursor = load_cursor(&cursor_path)?;
    let cursor_files = cursor.as_ref().map(|c| c.files.clone()).unwrap_or_default();

    let (effective_since_ms, use_cursor_offset) = match options.since_ms {
        Some(explicit) => (explicit, false),
        None => match cursor.as_ref().and_then(|c| c.last_run_ms) {
            Some(last_run_ms) => (last_run_ms, true),
            None => (options.now_ms.saturating_sub(DEFAULT_LOOKBACK_MS), false),
        },
    };

    let mut new_cursor_files = cursor_files.clone();
    let mut signals = Vec::new();
    let mut sources = SourcesSummary::default();
    let mut world_miner = WorldMiner::default();

    // 1. Ghost's own conversation logs & archives
    scan_ghost_conversations(
        &paths.ghost_data_dir,
        effective_since_ms,
        &cursor_files,
        &mut new_cursor_files,
        use_cursor_offset,
        &mut signals,
        &mut sources.ghost,
        &mut world_miner,
    );

    // 2. Ghost decisions.jsonl (3+ identical resolutions since cursor)
    let (decisions_new, repeated_decisions) = scan_ghost_decisions(&paths.ghost_data_dir.join(DECISIONS_FILENAME), effective_since_ms);
    sources.ghost.decisions_new = decisions_new;

    // 3. Override counts (Ghost lanes_audit + For you state.sqlite decision_audit)
    let mut unavailable = Vec::new();
    let mut counted = |scan: Result<(usize, usize), String>| {
        scan.unwrap_or_else(|error| {
            unavailable.push(error);
            (0, 0)
        })
    };
    let (ghost_lanes_total, ghost_lanes_overrides) = counted(scan_ghost_lanes_audit(
        &paths.ghost_data_dir.join(LANES_AUDIT_FILENAME),
        &paths.ghost_data_dir.join(DECISION_OVERRIDES_FILENAME),
        effective_since_ms,
    ));
    let (for_you_total, for_you_overrides) = counted(scan_for_you_audit(&paths.for_you_data_dir, effective_since_ms));
    let pending_overrides_total = for_you_overrides + ghost_lanes_overrides;
    let audit = AuditSummary {
        threshold: OVERRIDE_THRESHOLD,
        for_you_overrides,
        for_you_total,
        ghost_lanes_overrides,
        ghost_lanes_total,
        pending_overrides_total,
        decision_flywheel_ready: pending_overrides_total >= OVERRIDE_THRESHOLD,
        unavailable,
    };

    // 4. Optional local coding-agent logs (silently skipped if absent)
    for (sid, fp) in discover_agy_files(&paths.agy_dir) {
        let key = fp.display().to_string();
        if let Some(state) = scan_agy_file(&fp, &sid, effective_since_ms, cursor_files.get(&key), use_cursor_offset, &mut signals, &mut sources.agy) {
            new_cursor_files.insert(key, state);
        }
    }
    for (sid, fp) in discover_claude_files(&paths.claude_dir) {
        let key = fp.display().to_string();
        if let Some(state) =
            scan_claude_file(&fp, &sid, effective_since_ms, cursor_files.get(&key), use_cursor_offset, &mut signals, &mut sources.claude)
        {
            new_cursor_files.insert(key, state);
        }
    }
    for (sid, fp) in discover_codex_files(&paths.codex_dir) {
        let key = fp.display().to_string();
        if let Some(state) =
            scan_codex_file(&fp, &sid, effective_since_ms, cursor_files.get(&key), use_cursor_offset, &mut signals, &mut sources.codex)
        {
            new_cursor_files.insert(key, state);
        }
    }

    // Compute readiness before `--max` truncation so high-volume detection sees total volume.
    let signals_total = signals.len();
    let readiness = ReadinessSummary::compute(signals_total, options.min_signals, !repeated_decisions.is_empty(), audit.decision_flywheel_ready);

    // Cap to highest-signal items, then sort chronologically.
    if options.max_signals > 0 && signals.len() > options.max_signals {
        signals.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| b.ts_ms.cmp(&a.ts_ms)));
        signals.truncate(options.max_signals);
    }
    signals.sort_by(|a, b| a.ts_ms.cmp(&b.ts_ms).then_with(|| a.source.cmp(b.source)).then_with(|| a.session_id.cmp(&b.session_id)));

    let rejected_rules = load_rejected_rules(&paths.rejected_rules_file())?;
    let cursor_written = if options.advance {
        // Past the cursor they would never be counted.
        if !audit.unavailable.is_empty() {
            return Err(format!("Cursor not advanced, overrides were not counted: {}", audit.unavailable.join("; ")));
        }
        save_cursor(&cursor_path, options.now_ms, new_cursor_files)?;
        true
    } else {
        false
    };

    let world_signals = world_miner.finish(&paths.ghost_data_dir.join(WORLD_DIRNAME), options.now_ms, sources.ghost.turns_examined);
    let elapsed_ms = started.elapsed().as_millis() as u64;

    Ok(LearnReport {
        since: clock::iso(effective_since_ms),
        cursor_written,
        elapsed_ms,
        readiness,
        sources,
        signals,
        repeated_decisions,
        audit,
        rejected_rules,
        world_signals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch {
        root: PathBuf,
        paths: LearnPaths,
    }

    impl Scratch {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("ghost-learn-test-{}", crate::random::uuid()));
            std::fs::create_dir_all(&root).unwrap();
            let paths = LearnPaths {
                ghost_data_dir: root.join("data/ghost"),
                ghost_state_dir: root.join("state/ghost"),
                for_you_data_dir: root.join("data/for-you"),
                agy_dir: root.join("home/.gemini/antigravity-cli/brain"),
                claude_dir: root.join("home/.claude/projects"),
                codex_dir: root.join("home/.codex/sessions"),
            };
            Self { root, paths }
        }

        fn write(&self, rel: &Path, body: &str) {
            if let Some(parent) = rel.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(rel, body).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn base_now() -> i64 {
        clock::parse_iso("2026-12-18T12:00:00.000Z").unwrap()
    }

    fn opts(now_ms: i64) -> LearnOptions {
        LearnOptions { since_ms: None, advance: false, max_signals: DEFAULT_MAX_SIGNALS, min_signals: DEFAULT_MIN_SIGNALS, now_ms }
    }

    #[test]
    fn mines_ghost_live_and_archived_conversations_excluding_inbox_and_automated_prompts() {
        let s = Scratch::new();
        let live_log = s.paths.ghost_data_dir.join("conversation").join(LOG_FILENAME);
        let live_lines = [
            json!({ "type": "conversation", "createdAt": "2026-12-17T08:00:00.000Z" }),
            json!({ "type": "user", "at": "2026-12-17T08:01:00.000Z", "text": "<for-you>3 items</for-you>", "origin": "inbox" }),
            json!({ "type": "user", "at": "2026-12-17T08:02:00.000Z", "text": "Daily review: follow `ghost help review`.", "origin": "follow_up" }),
            json!({ "type": "assistant", "at": "2026-12-17T08:03:00.000Z", "content": [{ "type": "text", "text": "Drafted a three-paragraph reply." }] }),
            json!({ "type": "user", "at": "2026-12-17T08:04:00.000Z", "text": "Too long and smells like AI — going forward keep replies to one sentence." }),
            json!({ "type": "user", "at": "2026-12-17T08:05:00.000Z", "text": "ok" }),
            // Secondary lane maintains its own prior assistant context.
            json!({ "type": "assistant", "at": "2026-12-17T08:06:00.000Z", "lane": "l2", "content": [{ "type": "text", "text": "Added five helper flags." }] }),
            json!({ "type": "user", "at": "2026-12-17T08:07:00.000Z", "lane": "l2", "text": "No, simplify this and drop the extra flags." }),
        ];
        s.write(&live_log, &(live_lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n"));

        let archived_log = s.paths.ghost_data_dir.join("archive").join("2026-12-16T09-00-00Z.jsonl");
        let archived_lines = [
            json!({ "type": "assistant", "at": "2026-12-16T09:00:00.000Z", "content": [{ "type": "text", "text": "Sent draft notes." }] }),
            json!({ "type": "user", "at": "2026-12-16T09:05:00.000Z", "text": "Why did you add a closing offer? Never add closing offers." }),
        ];
        s.write(&archived_log, &(archived_lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n"));

        let report = run_learn(&s.paths, &opts(base_now())).unwrap();
        assert!(!report.cursor_written);
        assert!(!s.paths.cursor_file().exists(), "read-only default must never write cursor");
        assert_eq!(report.sources.ghost.files_scanned, 2);
        assert_eq!(report.sources.ghost.signals, 3);
        assert_eq!(report.signals.len(), 3);
        // Sorted chronologically: archived turn first, then live main lane, then live l2 lane.
        assert_eq!(report.signals[0].session_id, "2026-12-16T09-00-00Z");
        assert_eq!(report.signals[0].prior_assistant, "Sent draft notes.");
        assert_eq!(report.signals[1].session_id, "current");
        assert_eq!(report.signals[1].prior_assistant, "Drafted a three-paragraph reply.");
        assert!(report.signals[1].categories.contains(&"copy_style_edit"));
        assert!(report.signals[1].categories.contains(&"explicit_decision_override"));
        assert_eq!(report.signals[2].prior_assistant, "Added five helper flags.");
        assert!(report.signals[2].categories.contains(&"scope_cut"));
    }

    #[test]
    fn finds_repeated_ask_question_decisions_since_cursor() {
        let s = Scratch::new();
        let decisions = s.paths.ghost_data_dir.join(DECISIONS_FILENAME);
        let rows = [
            // Older than 7d lookback — excluded
            json!({ "at": "2026-12-01T10:00:00.000Z", "question": "Allow read-only mail?", "picked": ["Allow once"], "cancelled": false }),
            // Cancelled — excluded
            json!({ "at": "2026-12-17T10:00:00.000Z", "question": "Allow read-only mail?", "picked": ["Allow once"], "cancelled": true }),
            // 3 identical recent resolutions (with minor punctuation/case variance) -> surfaced!
            json!({ "at": "2026-12-17T11:00:00.000Z", "question": "Allow read-only mail?", "picked": ["Allow once"], "cancelled": false }),
            json!({ "at": "2026-12-17T12:00:00.000Z", "question": "allow read-only mail", "picked": ["Allow once"], "cancelled": false }),
            json!({ "at": "2026-12-18T09:00:00.000Z", "question": "Allow read-only mail?", "picked": ["allow once."], "cancelled": false }),
            // Only 2 repeats -> below threshold of 3
            json!({ "at": "2026-12-17T13:00:00.000Z", "question": "Archive receipts?", "picked": ["Yes"], "cancelled": false }),
            json!({ "at": "2026-12-17T14:00:00.000Z", "question": "Archive receipts?", "picked": ["Yes"], "cancelled": false }),
        ];
        s.write(&decisions, &(rows.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n"));

        let report = run_learn(&s.paths, &opts(base_now())).unwrap();
        assert_eq!(report.sources.ghost.decisions_new, 5);
        assert_eq!(report.repeated_decisions.len(), 1);
        assert_eq!(report.repeated_decisions[0].count, 3);
        assert_eq!(report.repeated_decisions[0].question, "Allow read-only mail?");
        assert_eq!(report.repeated_decisions[0].picked, vec!["Allow once"]);
        assert!(report.readiness.ready);
        assert_eq!(report.readiness.urgency, "high");
        assert_eq!(report.readiness.reason, "repeated_decisions");
    }

    #[test]
    fn filters_non_human_agy_claude_and_codex_sessions_while_keeping_real_human_turns() {
        let s = Scratch::new();

        // AGY 1: swarm worker (must be filtered)
        let agy_swarm = s.paths.agy_dir.join("swarm-worker-1/.system_generated/logs/transcript.jsonl");
        s.write(
            &agy_swarm,
            &format!(
                "{}\n{}\n",
                json!({ "type": "SYSTEM_MESSAGE", "content": "You have just started. Your assignment (recorded on the board as #5): do work." }),
                json!({ "type": "USER_INPUT", "source": "USER_EXPLICIT", "created_at": "2026-12-18T10:00:00Z", "content": "Never do that!" }),
            ),
        );

        // AGY 2: real human with compaction wrapper + real pushback
        let agy_human = s.paths.agy_dir.join("human-session-1/.system_generated/logs/transcript.jsonl");
        s.write(
            &agy_human,
            &format!(
                "{}\n{}\n{}\n{}\n",
                json!({ "type": "USER_INPUT", "source": "USER_EXPLICIT", "created_at": "2026-12-18T09:00:00Z", "content": "<CONTEXT_SUMMARY>old summary</CONTEXT_SUMMARY>" }),
                json!({ "type": "USER_INPUT", "source": "SUBAGENT", "created_at": "2026-12-18T09:01:00Z", "content": "Always fail this subagent turn" }),
                json!({ "type": "PLANNER_RESPONSE", "content": "Added a retry queue and wrapper daemon." }),
                json!({ "type": "USER_INPUT", "source": "USER_EXPLICIT", "created_at": "2026-12-18T09:05:00Z", "content": "<USER_REQUEST>\nNo, that is overkill. Remove the wrapper daemon.\n</USER_REQUEST>" }),
            ),
        );

        // Claude 1: subagents/ dir (must be ignored completely)
        let claude_sub = s.paths.claude_dir.join("proj-a/subagents/sub-1.jsonl");
        s.write(
            &claude_sub,
            &format!(
                "{}\n",
                json!({ "type": "user", "entrypoint": "cli", "timestamp": "2026-12-18T10:00:00Z", "message": { "content": "Never add this from subagent." } }),
            ),
        );

        // Claude 2: sdk-cli automated session (must be filtered)
        let claude_sdk = s.paths.claude_dir.join("proj-a/sdk-run.jsonl");
        s.write(
            &claude_sdk,
            &format!(
                "{}\n",
                json!({ "type": "user", "entrypoint": "sdk-cli", "timestamp": "2026-12-18T10:00:00Z", "message": { "content": "Actually fix this." } }),
            ),
        );

        // Claude 3: crash hook turn 0 (skip turn 0, keep human follow-up turn 1)
        let claude_crash = s.paths.claude_dir.join("proj-a/crash-followup.jsonl");
        s.write(
            &claude_crash,
            &format!(
                "{}\n{}\n{}\n",
                json!({ "type": "user", "entrypoint": "cli", "timestamp": "2026-12-18T10:00:00Z", "message": { "content": "A process crashed on this omarchy machine and I want to know why." } }),
                json!({ "type": "assistant", "message": { "content": [{ "type": "text", "text": "It crashed in libfoo." }] } }),
                json!({ "type": "user", "entrypoint": "cli", "timestamp": "2026-12-18T10:02:00Z", "message": { "content": "Explain why it did not clean up the lock file." } }),
            ),
        );

        // Codex 1: codex_exec worker (must be filtered)
        let codex_exec = s.paths.codex_dir.join("2026/12/18/rollout-exec.jsonl");
        s.write(
            &codex_exec,
            &format!(
                "{}\n{}\n",
                json!({ "type": "session_meta", "timestamp": "2026-12-18T10:00:00Z", "payload": { "originator": "codex_exec", "source": "exec", "cwd": "/home/u/repo" } }),
                json!({ "type": "response_item", "timestamp": "2026-12-18T10:01:00Z", "payload": { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Never keep this worker output." }] } }),
            ),
        );

        // Codex 2: ghost-owned Codex session (must be filtered to avoid duplicating Ghost logs)
        let codex_ghost = s.paths.codex_dir.join("2026/12/18/rollout-ghost.jsonl");
        s.write(
            &codex_ghost,
            &format!(
                "{}\n{}\n",
                json!({ "type": "session_meta", "timestamp": "2026-12-18T10:00:00Z", "payload": { "originator": "ghost", "source": "vscode", "cwd": "/home/u/repo" } }),
                json!({ "type": "response_item", "timestamp": "2026-12-18T10:01:00Z", "payload": { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Always skip ghost-owned codex logs." }] } }),
            ),
        );

        // Codex 3: interactive TUI session (must be kept, skipping <environment_context>)
        let codex_tui = s.paths.codex_dir.join("2026/12/18/rollout-tui.jsonl");
        s.write(
            &codex_tui,
            &format!(
                "{}\n{}\n{}\n{}\n",
                json!({ "type": "session_meta", "timestamp": "2026-12-18T10:00:00Z", "payload": { "originator": "codex-tui", "source": "vscode", "cwd": "/home/u/repo" } }),
                json!({ "type": "response_item", "timestamp": "2026-12-18T10:00:01Z", "payload": { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "<environment_context>cwd=/home/u/repo</environment_context>" }] } }),
                json!({ "type": "response_item", "timestamp": "2026-12-18T10:01:00Z", "payload": { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "Used verbose JSON labels." }] } }),
                json!({ "type": "response_item", "timestamp": "2026-12-18T10:03:00Z", "payload": { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "Make the labels cleaner and more concise." }] } }),
            ),
        );

        let report = run_learn(&s.paths, &opts(base_now())).unwrap();
        assert_eq!(report.sources.agy.sessions_kept, 1);
        assert_eq!(report.sources.agy.sessions_filtered, 1);
        assert_eq!(report.sources.claude.sessions_kept, 1);
        assert_eq!(report.sources.claude.sessions_filtered, 1);
        assert_eq!(report.sources.codex.sessions_kept, 1);
        assert_eq!(report.sources.codex.sessions_filtered, 2);

        assert_eq!(report.signals.len(), 3);
        assert_eq!(report.signals[0].source, "agy");
        assert!(report.signals[0].user_text.contains("overkill"));
        assert_eq!(report.signals[0].prior_assistant, "Added a retry queue and wrapper daemon.");
        assert_eq!(report.signals[1].source, "claude");
        assert!(report.signals[1].user_text.contains("lock file"));
        assert_eq!(report.signals[1].prior_assistant, "It crashed in libfoo.");
        assert_eq!(report.signals[2].source, "codex");
        assert!(report.signals[2].user_text.contains("more concise"));
        assert_eq!(report.signals[2].prior_assistant, "Used verbose JSON labels.");
    }

    #[test]
    fn cursor_stays_readonly_until_advance_and_increments_cleanly() {
        let s = Scratch::new();
        let live_log = s.paths.ghost_data_dir.join("conversation").join(LOG_FILENAME);
        let first = json!({ "type": "user", "at": "2026-12-18T10:00:00.000Z", "text": "Stop adding filler to short replies." });
        s.write(&live_log, &format!("{first}\n"));

        // Default run: read-only, no cursor file created.
        let r1 = run_learn(&s.paths, &opts(base_now())).unwrap();
        assert!(!r1.cursor_written);
        assert!(!s.paths.cursor_file().exists());
        assert_eq!(r1.signals.len(), 1);

        // Advance run: writes mode-0600 cursor inside mode-0700 state dir.
        let r2 = run_learn(&s.paths, &LearnOptions { advance: true, ..opts(base_now()) }).unwrap();
        assert!(r2.cursor_written);
        assert!(s.paths.cursor_file().is_file());
        assert_eq!(std::fs::metadata(s.paths.cursor_file()).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&s.paths.ghost_state_dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(r2.signals.len(), 1);

        // Subsequent run without new data: 0 signals.
        let r3 = run_learn(&s.paths, &opts(base_now() + 5_000)).unwrap();
        assert_eq!(r3.signals.len(), 0);

        // Appending a new turn surfaces ONLY the new turn!
        let second = json!({ "type": "user", "at": "2026-12-18T12:01:00.000Z", "text": "Always prefer direct answers." });
        s.write(&live_log, &format!("{first}\n{second}\n"));
        let r4 = run_learn(&s.paths, &opts(base_now() + 90_000)).unwrap();
        assert_eq!(r4.signals.len(), 1);
        assert!(r4.signals[0].user_text.contains("direct answers"));
    }

    #[test]
    fn reject_deduplicates_normalized_rules_with_0600_permissions() {
        let s = Scratch::new();
        let path = s.paths.rejected_rules_file();

        let first = record_rejected_rules(&path, &["- Never use emoji.".to_string()], base_now()).unwrap();
        assert!(first.written);
        assert_eq!(first.recorded.len(), 1);
        assert_eq!(first.recorded[0].normalized, "never use emoji");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        // Same rule with different case/punctuation/whitespace is skipped as a duplicate.
        let dup = record_rejected_rules(&path, &["  NEVER   use emoji!! ".to_string(), "Keep replies short".to_string()], base_now() + 1000).unwrap();
        assert!(dup.written);
        assert_eq!(dup.recorded.len(), 1);
        assert_eq!(dup.skipped_duplicates.len(), 1);
        assert_eq!(dup.rejected_rules.len(), 2);

        // Re-rejecting only duplicates does not rewrite.
        let noop = record_rejected_rules(&path, &["keep replies short.".to_string()], base_now() + 2000).unwrap();
        assert!(!noop.written);
        assert_eq!(noop.recorded.len(), 0);
        assert_eq!(noop.skipped_duplicates.len(), 1);
        assert_eq!(noop.rejected_rules.len(), 2);
    }

    #[test]
    fn a_cursor_or_rejected_rules_that_do_not_read_are_an_error_and_stay_as_they_were() {
        let s = Scratch::new();
        s.write(&s.paths.cursor_file(), "{ cut");
        assert!(run_learn(&s.paths, &LearnOptions { advance: true, ..opts(base_now()) }).is_err());
        assert_eq!(std::fs::read_to_string(s.paths.cursor_file()).unwrap(), "{ cut");
        let rules = s.paths.rejected_rules_file();
        std::fs::write(&rules, [0xff, 0xfe]).unwrap();
        assert!(record_rejected_rules(&rules, &["Be brief".to_string()], base_now()).is_err());
        assert_eq!(std::fs::read(&rules).unwrap(), [0xff, 0xfe]);
    }

    #[test]
    fn computes_override_totals_and_decision_flywheel_ready_threshold() {
        let s = Scratch::new();
        let lanes_path = s.paths.ghost_data_dir.join(LANES_AUDIT_FILENAME);
        let sqlite_path = s.paths.for_you_data_dir.join(FOR_YOU_STATE_SQLITE_FILENAME);

        // 5 Ghost lane overrides + 9 For you overrides = 14 -> NOT ready (< 15).
        let mut lane_lines = Vec::new();
        for i in 0..5 {
            lane_lines.push(
                json!({
                    "id": format!("l{i}"),
                    "at": base_now() - 10_000,
                    "need_lane": true,
                    "need_route": false,
                    "outcome": "override_lane",
                    "outcome_at": base_now() - 5_000
                })
                .to_string(),
            );
        }
        // Non-override lane row (no outcome)
        lane_lines.push(json!({ "id": "ok", "at": base_now() - 10_000, "need_lane": true, "need_route": false }).to_string());
        s.write(&lanes_path, &(lane_lines.join("\n") + "\n"));

        let mut fy_lines = Vec::new();
        for i in 0..9 {
            fy_lines.push(
                json!({
                    "itemId": format!("i{i}"),
                    "kept": true,
                    "outcome": "dismissed",
                    "outcomeAt": "2026-12-18T11:00:00Z"
                })
                .to_string(),
            );
        }
        // Normal kept+done row (NOT an override)
        fy_lines.push(json!({ "itemId": "ok1", "kept": true, "outcome": "done", "outcomeAt": "2026-12-18T11:00:00Z" }).to_string());
        let write_fy_sqlite = |rows: &[String]| {
            let _ = std::fs::remove_file(&sqlite_path);
            let mut sql = String::from("CREATE TABLE decision_audit (seq INTEGER PRIMARY KEY AUTOINCREMENT, json TEXT NOT NULL);");
            for line in rows {
                let escaped = line.replace('\'', "''");
                sql.push_str(&format!("INSERT INTO decision_audit (json) VALUES ('{escaped}');"));
            }
            crate::archive_index::write_test_sqlite(&sqlite_path, &sql).unwrap();
        };
        // An older for-you's data, or a database that does not read, is said, and the cursor stays.
        for (name, body) in [("decision_audit.jsonl", "{}"), (FOR_YOU_STATE_SQLITE_FILENAME, "not a database")] {
            s.write(&s.paths.for_you_data_dir.join(name), body);
            let blind = run_learn(&s.paths, &opts(base_now())).unwrap();
            assert_eq!((blind.audit.unavailable.len(), blind.audit.pending_overrides_total), (1, 5), "{name}");
            assert!(blind.render_human().contains("Overrides not counted: "));
            assert!(run_learn(&s.paths, &LearnOptions { advance: true, ..opts(base_now()) }).is_err());
            assert!(!s.paths.cursor_file().exists());
        }
        write_fy_sqlite(&fy_lines);

        let below = run_learn(&s.paths, &opts(base_now())).unwrap();
        assert_eq!(below.audit.ghost_lanes_overrides, 5);
        assert_eq!(below.audit.ghost_lanes_total, 6);
        assert_eq!(below.audit.for_you_overrides, 9);
        assert_eq!(below.audit.for_you_total, 10);
        assert_eq!(below.audit.pending_overrides_total, 14);
        assert!(!below.audit.decision_flywheel_ready);
        assert!(!below.readiness.ready);
        assert_eq!(below.readiness.urgency, "none");
        assert_eq!(below.readiness.reason, "insufficient_data");

        // Adding 1 more For you `undone` override crosses the 15 threshold!
        fy_lines.push(json!({ "itemId": "u1", "kept": false, "outcome": "undone", "outcomeAt": "2026-12-18T11:30:00Z" }).to_string());
        write_fy_sqlite(&fy_lines);

        let ready = run_learn(&s.paths, &opts(base_now())).unwrap();
        assert_eq!(ready.audit.for_you_total, 11);
        assert_eq!(ready.audit.for_you_overrides, 10);
        assert_eq!(ready.audit.pending_overrides_total, 15);
        assert!(ready.audit.decision_flywheel_ready);
        assert!(ready.readiness.ready);
        assert_eq!(ready.readiness.urgency, "high");
        assert_eq!(ready.readiness.reason, "override_threshold");
    }

    #[test]
    fn caps_signals_by_highest_score_then_orders_chronologically() {
        let s = Scratch::new();
        let live_log = s.paths.ghost_data_dir.join("conversation").join(LOG_FILENAME);
        let lines = [
            // Low score (why_probe = 1), earliest
            json!({ "type": "user", "at": "2026-12-18T08:00:00.000Z", "text": "Why did it fail?" }),
            // High score (pushback + copy_style + scope_cut + override = 8), middle
            json!({ "type": "user", "at": "2026-12-18T09:00:00.000Z", "text": "Wrong tone, smells like AI — remove filler and always keep it short." }),
            // Medium score (scope_cut + override = 4), latest
            json!({ "type": "user", "at": "2026-12-18T10:00:00.000Z", "text": "Always simplify and drop unused flags." }),
        ];
        s.write(&live_log, &(lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n"));

        let capped = run_learn(&s.paths, &LearnOptions { max_signals: 2, ..opts(base_now()) }).unwrap();
        assert_eq!(capped.signals.len(), 2);
        assert_eq!(capped.readiness.signals_total, 3);
        // Kept the two highest-scoring items, returned in chronological order!
        assert!(capped.signals[0].user_text.contains("Wrong tone"));
        assert!(capped.signals[1].user_text.contains("Always simplify"));
        assert!(capped.signals[0].ts_ms < capped.signals[1].ts_ms);
    }

    #[test]
    fn readiness_gate_distinguishes_quiet_normal_and_high_volume_periods() {
        let s = Scratch::new();
        let live_log = s.paths.ghost_data_dir.join("conversation").join(LOG_FILENAME);

        let write_n = |count: usize| {
            let lines: Vec<String> = (0..count)
                .map(|i| {
                    let at = clock::iso(base_now() - ((count - i) as i64) * 1_000);
                    json!({ "type": "user", "at": at, "text": format!("Always keep update #{i} concise.") }).to_string()
                })
                .collect();
            s.write(&live_log, &(lines.join("\n") + "\n"));
        };

        // Quiet/vacation period (< 10 signals): not ready, urgency none.
        write_n(4);
        let quiet = run_learn(&s.paths, &opts(base_now())).unwrap();
        assert_eq!(quiet.readiness.signals_total, 4);
        assert_eq!(quiet.readiness.min_signals, 10);
        assert_eq!(quiet.readiness.high_volume_signals, 40);
        assert!(!quiet.readiness.ready);
        assert_eq!(quiet.readiness.urgency, "none");
        assert_eq!(quiet.readiness.reason, "insufficient_data");

        // Lowering --min-signals makes 4 signals ready at normal urgency.
        let custom_min = run_learn(&s.paths, &LearnOptions { min_signals: 4, ..opts(base_now()) }).unwrap();
        assert!(custom_min.readiness.ready);
        assert_eq!(custom_min.readiness.urgency, "normal");
        assert_eq!(custom_min.readiness.reason, "weekly_threshold");

        // Normal weekly volume (10..39 signals): ready, urgency normal.
        write_n(15);
        let normal = run_learn(&s.paths, &opts(base_now())).unwrap();
        assert_eq!(normal.readiness.signals_total, 15);
        assert!(normal.readiness.ready);
        assert_eq!(normal.readiness.urgency, "normal");
        assert_eq!(normal.readiness.reason, "weekly_threshold");

        // High volume (>= 40 signals): ready, urgency high — even when --max truncates returned list!
        write_n(42);
        let high = run_learn(&s.paths, &LearnOptions { max_signals: 10, ..opts(base_now()) }).unwrap();
        assert_eq!(high.signals.len(), 10);
        assert_eq!(high.readiness.signals_total, 42);
        assert!(high.readiness.ready);
        assert_eq!(high.readiness.urgency, "high");
        assert_eq!(high.readiness.reason, "high_volume");
    }

    #[test]
    fn mines_world_skill_candidates_cli_recoveries_and_failing_skills() {
        let s = Scratch::new();
        let skill_dir = s.paths.ghost_data_dir.join("world/skills");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let broken = skill_dir.join("gh-checkup");
        std::fs::write(&broken, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o700)).unwrap();

        let live_log = s.paths.ghost_data_dir.join("conversation").join(LOG_FILENAME);
        let mut heavy_parts: Vec<Value> = (0..15)
            .map(|i| {
                let cmd = if i % 2 == 0 { "gh api notifications" } else { "hey box view imbox" };
                json!({ "type": "toolCall", "id": format!("t{i}"), "name": "bash", "arguments": { "command": cmd } })
            })
            .collect();
        heavy_parts.push(json!({ "type": "toolCall", "id": "f1", "name": "bash", "arguments": { "command": "hey archive 42" }, "failed": true }));
        heavy_parts.push(json!({ "type": "toolCall", "id": "r1", "name": "bash", "arguments": { "command": "hey move --to feed 42" } }));
        heavy_parts.push(
            json!({ "type": "toolCall", "id": "s1", "name": "bash", "arguments": { "command": "ghost world run gh-checkup" }, "failed": true }),
        );

        let turn = json!({ "type": "assistant", "at": "2026-12-18T09:00:00.000Z", "content": heavy_parts });
        let turn2 = json!({ "type": "assistant", "at": "2026-12-18T10:00:00.000Z", "content": heavy_parts });
        s.write(&live_log, &format!("{turn}\n{turn2}\n"));

        let report = run_learn(&s.paths, &opts(base_now())).unwrap();
        assert_eq!(report.world_signals.skill_candidates.len(), 1);
        assert_eq!(report.world_signals.skill_candidates[0].turns, 2);
        assert!(report.world_signals.skill_candidates[0].tools.contains(&"gh".to_string()));
        assert_eq!(report.world_signals.map_fixes.len(), 1);
        assert_eq!(report.world_signals.map_fixes[0].binary, "hey");
        assert_eq!(report.world_signals.map_fixes[0].failed_cmd, "hey archive 42");
        assert_eq!(report.world_signals.map_fixes[0].recovered_cmd, "hey move --to feed 42");
        assert_eq!(report.world_signals.failing_skills.len(), 1);
        assert_eq!(report.world_signals.failing_skills[0].name, "gh-checkup");
        assert_eq!(report.world_signals.failing_skills[0].failures, 2);
    }
}
