//! The ghost's one conversation, as ghostd hosts it: each turn is delegated
//! to `agy` (`agy_turn.rs`) in the conversation directory with the ghost's
//! persona and curated `<for-you>` context, its output streamed to clients and
//! recorded in the conversation log.
use crate::abort::Abort;
use crate::attachments::{Attachment, read_attachment, save_attachment};
use crate::clock;
use crate::conversation_log::{
    AssistantPart, LogEntry, LogState, Origin, append_log, bounded_entry, log_path, log_state, new_conversation_entry, read_log, transcript_page,
};
use crate::env::Env;
use crate::error::{GhostError, Result};
use crate::home::{Home, is_seeded_instructions};
use crate::log::Logger;
use crate::persona::{GhostSystemPromptInput, build_ghost_system_prompt};
use crate::process::{ProcessOptions, run_process, signal_name};
use crate::prompt_policy::stable_policy_sections;
use crate::sidecars::{read_read_at, write_read_at};
use crate::text;
use crate::turn::{Answerer, Answering, ElicitationReply, NO_MODEL, OwnerQuestion, PassEvent, PassInput};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The live tail of a tool's output shown on its card.
const TOOL_SUMMARY_MAX: usize = 800;
const DEFAULT_TRANSCRIPT_LIMIT: usize = 1_000;
const MAX_TRANSCRIPT_LIMIT: usize = 2_000;

/// Where a turn's events go (the turn wire, CONTRACTS.md).
pub type Emit = Arc<dyn Fn(Value) + Send + Sync>;
type AppUrl = Box<dyn Fn() -> Option<String> + Send + Sync>;

pub struct ConversationHostOptions {
    /// The ghost home.
    pub ghost: Home,
    pub owner_home: PathBuf,
    pub logger: Logger,
    /// The app's link to this machine, for an alert's `url`.
    pub app_url: Option<AppUrl>,
    /// What answers turns (`agy_turn.rs`; a test supplies a script); without one no turn can run.
    pub answerer: Option<Arc<dyn Answerer>>,
    /// The environment commands run with.
    pub env: Env,
    /// The owner's devices that get an alert when a turn ends.
    pub push: Arc<crate::push::Push>,
    /// The desktop's notifier (`omarchy-notification-send`), where there is one: a turn that failed is said with it.
    pub notifier: Option<PathBuf>,
    /// What runs this daemon, so the desktop widget learns when a newer build is on disk.
    pub running_source: Option<crate::running_source::RunningSource>,
}

struct PendingQuestion {
    question: OwnerQuestion,
    reply: Arc<(Mutex<Option<ElicitationReply>>, Condvar)>,
}

struct LiveTurn {
    /// The owner's queued messages, in order, which a client shows.
    follow_ups: Vec<String>,
    /// The turn's own stream, which announces each change to `follow_ups`.
    emit: Emit,
    /// Active mid-turn `ask_question` elicitation waiting on `POST /api/conversation/answer`.
    question: Option<PendingQuestion>,
}

struct Listener {
    id: u64,
    listen: Arc<dyn Fn(&Value) + Send + Sync>,
    close: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct State {
    /// The running turn, while it takes follow-ups; an owner `!command` has none.
    live: Option<LiveTurn>,
    /// The admitted turn's stop: the turn outlives its client, so only `stop_turn` or shutdown ends it early.
    admission: Option<Abort>,
    /// While it is being trashed the conversation admits no turn and no second trashing.
    reserved: bool,
    listeners: Vec<Listener>,
    next_listener: u64,
    shutting_down: bool,
    /// The requests to the model/decision models since ghostd started, and their tokens added up.
    spent: (u64, crate::turn::Usage),
    /// What the running turn is doing now, for the desktop's widget: the command it runs, or that it is asking.
    doing: Option<String>,
    /// Pending debounced ambient For you refresh triggered by arriving inbox/polled/posted items.
    for_you_dirty: bool,
    for_you_refreshing: bool,
}

type FileStamp = (u64, u64, u64, i64, i64, i64, i64);

#[derive(Default)]
struct LogCache {
    stamp: Option<FileStamp>,
    entries: Arc<Vec<LogEntry>>,
    state: LogState,
}

fn file_stamp(path: &Path) -> std::io::Result<Option<FileStamp>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some((meta.dev(), meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

struct Inner {
    ghost: Home,
    owner_home: PathBuf,
    logger: Logger,
    app_url: Option<AppUrl>,
    notifier: Option<PathBuf>,
    running_source: Option<crate::running_source::RunningSource>,
    answerer: Option<Arc<dyn Answerer>>,
    env: Env,
    push: Arc<crate::push::Push>,
    state: Mutex<State>,
    /// Held across a rewrite of the read mark, so two of them cannot interleave a read and a write.
    read_mark: Mutex<()>,
    /// Serializes writes and shutdown removal of the widget's `state.json`.
    state_file: Mutex<()>,
    /// Cached parsed `.conversation.jsonl` and its summary, validated against file metadata on read.
    log_cache: Mutex<LogCache>,
    /// Signalled when the daemon shuts down.
    wake: std::sync::Condvar,
    /// The owner's documents, the ghost's notes among them, as last seen (`changes.rs`): made at the first pass.
    watch: Mutex<Option<crate::changes::Watch>>,
    /// What arrived for the owner while they were away (`inbox.rs`); None, this ghost watches nothing.
    inbox: Mutex<Option<Arc<crate::inbox::Inbox>>>,
    /// Wake handle for background `sources` pollers (`sources_poll.rs`), used for on-demand refresh and post-undo sync.
    poll_control: Mutex<Option<crate::sources_poll::PollControl>>,
    /// Decision-filtered For you feed (`for_you.rs`), kept in `for-you.json` inside the ghost home.
    for_you: Arc<crate::for_you::ForYou>,
}

#[derive(Clone)]
pub struct ConversationHost {
    inner: Arc<Inner>,
}

/// An admitted turn: the conversation is held until `run` returns (or this is dropped).
pub struct TurnAdmission {
    host: ConversationHost,
    prompt: String,
    command: Option<OwnerCommand>,
    abort: Abort,
    active: bool,
}

impl Drop for TurnAdmission {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.host.inner.state.lock().unwrap();
            if let Some(pending) = state.live.as_mut().and_then(|t| t.question.take()) {
                let mut slot = pending.reply.0.lock().unwrap();
                if slot.is_none() {
                    *slot = Some(ElicitationReply::Cancel);
                    pending.reply.1.notify_all();
                }
            }
            state.admission = None;
            state.live = None;
            state.doing = None;
        }
    }
}

#[derive(Clone)]
struct OwnerCommand {
    command: String,
    excluded: bool,
}

/// One pass: what it said and did, and how it ended.
/// The id a failed turn's notification is sent under, so that the next one takes its place.
const FAILURE_NOTICE: &str = "771700";

/// The least time between two tellings of what the ghost is thinking or writing.
const DOING_EVERY: std::time::Duration = std::time::Duration::from_millis(900);

struct PassResult {
    content: Vec<AssistantPart>,
    error: Option<String>,
    aborted: bool,
}

fn tail(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(if text::len(trimmed) > TOOL_SUMMARY_MAX { format!("…{}", text::suffix(trimmed, TOOL_SUMMARY_MAX)) } else { trimmed.to_string() })
}

/// An owner `!command` (`!!` keeps it out of the ghost's context), or None for
/// a prompt. A message that opens with an attached photo, `![image](…)`, is a
/// prompt.
fn owner_command(prompt: &str) -> Option<OwnerCommand> {
    let trimmed = prompt.trim();
    if trimmed.starts_with("![") {
        return None;
    }
    let (rest, excluded) = match trimmed.strip_prefix("!!") {
        Some(rest) => (rest, true),
        None => (trimmed.strip_prefix('!')?, false),
    };
    Some(OwnerCommand { command: rest.trim_start().to_string(), excluded })
}

fn error_event(reason: &str, message: &str) -> Value {
    json!({ "type": "error", "reason": reason, "errorMessage": message })
}

/// Dynamic decision-model availability section appended to the rendered persona so every
/// conversational runtime knows whether `ghost decide` is ready (and whether it is local or cloud).
fn render_decision_model_section(deciding: Option<&Answering>) -> String {
    match deciding {
        Some(active) => {
            let label = active.chosen.as_deref().or(active.name.as_deref()).unwrap_or("local");
            let place = if active.cloud { "cloud; data leaves this machine" } else { "local" };
            format!(
                "## Decision model\nActive: {label} ({place}). Use `ghost decide` to classify or triage multiple items (mail, chats, lists) instead of reading every item into context; run `ghost help decide` for usage."
            )
        }
        None => "## Decision model\nNone configured (`ghost decide model list` shows options; `ghost help decide` for details).".to_string(),
    }
}

impl ConversationHost {
    pub fn new(options: ConversationHostOptions) -> Self {
        let env = options.env;
        let for_you = Arc::new(crate::for_you::ForYou::open(crate::for_you::path(&options.ghost.dir)));
        Self {
            inner: Arc::new(Inner {
                ghost: options.ghost,
                owner_home: options.owner_home,
                logger: options.logger,
                app_url: options.app_url,
                notifier: options.notifier,
                running_source: options.running_source,
                answerer: options.answerer,
                env,
                push: options.push,
                state: Mutex::new(State::default()),
                read_mark: Mutex::new(()),
                state_file: Mutex::new(()),
                log_cache: Mutex::new(LogCache::default()),
                wake: std::sync::Condvar::new(),
                watch: Mutex::new(None),
                inbox: Mutex::new(None),
                poll_control: Mutex::new(None),
                for_you,
            }),
        }
    }

    /// The conversation directory: where the model's commands run, holding the log and the sidecars.
    fn dir(&self) -> PathBuf {
        self.inner.ghost.conversation_dir()
    }

    /// Read the conversation log and its summary, serving from cache when the file metadata is unchanged.
    fn cached_log(&self) -> Result<(Arc<Vec<LogEntry>>, LogState)> {
        let dir = self.dir();
        let path = log_path(&dir);
        let mut cache = self.inner.log_cache.lock().unwrap();
        let stamp = file_stamp(&path)?;
        if stamp.is_none() {
            if cache.stamp.is_some() {
                *cache = LogCache::default();
            }
            return Ok((Arc::default(), LogState::default()));
        }
        if cache.stamp == stamp {
            return Ok((cache.entries.clone(), cache.state.clone()));
        }
        let entries = read_log(&dir)?.unwrap_or_default();
        let state = log_state(&entries);
        let entries = Arc::new(entries);
        cache.stamp = file_stamp(&path)?;
        cache.entries = entries.clone();
        cache.state = state.clone();
        Ok((entries, state))
    }

    /// Append to the conversation log and update the in-memory cache incrementally when it was warm.
    fn append_entries(&self, entries: &[LogEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let dir = self.dir();
        let path = log_path(&dir);
        let mut cache = self.inner.log_cache.lock().unwrap();
        let before = file_stamp(&path)?;
        let warm = cache.stamp.is_some() && cache.stamp == before;
        let fresh_start = before.is_none() && cache.stamp.is_none();
        append_log(&dir, entries)?;
        let after = file_stamp(&path)?;
        if warm || fresh_start {
            let cache = &mut *cache;
            let list = Arc::make_mut(&mut cache.entries);
            if fresh_start {
                list.clear();
                cache.state = LogState::default();
            }
            for entry in entries {
                let stored = bounded_entry(entry);
                cache.state.observe(&stored);
                list.push(stored);
            }
            cache.stamp = after;
        } else {
            cache.stamp = None;
        }
        Ok(())
    }

    /// The inbox this ghost is handed from, set once as the daemon starts its watchers.
    pub fn set_inbox(&self, inbox: Arc<crate::inbox::Inbox>) {
        *self.inner.inbox.lock().unwrap() = Some(inbox);
    }

    pub fn inbox(&self) -> Option<Arc<crate::inbox::Inbox>> {
        self.inner.inbox.lock().unwrap().clone()
    }

    /// Shared For you store (used by `sources_poll::watch` to update polled snapshots).
    pub fn for_you_store(&self) -> Arc<crate::for_you::ForYou> {
        self.inner.for_you.clone()
    }

    /// Connect the wakeable `sources` poller controller (`sources_poll.rs`).
    pub fn set_poll_control(&self, control: crate::sources_poll::PollControl) {
        *self.inner.poll_control.lock().unwrap() = Some(control);
    }

    fn poll_control(&self) -> Option<crate::sources_poll::PollControl> {
        self.inner.poll_control.lock().unwrap().clone()
    }

    /// A polled source's snapshot changed (`sources_poll.rs`): refresh For you and notify clients.
    pub fn sources_changed(&self) {
        self.schedule_for_you_refresh();
    }

    /// Say how the ghost stands again: something arrived (`inbox.rs`).
    pub fn arrived(&self) {
        self.publish();
        self.schedule_for_you_refresh();
    }

    fn documents_dir(&self) -> PathBuf {
        crate::xdg::documents_dir(&self.inner.env, &self.inner.owner_home)
    }

    fn configured_sources(&self) -> std::collections::BTreeMap<String, crate::config::SourceConfig> {
        let path = crate::config::config_path(&self.inner.env, &self.inner.owner_home);
        crate::config::read_sources(&path).unwrap_or_default()
    }

    fn decide_internal(
        &self,
        request: &crate::decision::DecisionRequest,
        abort: &Abort,
    ) -> std::result::Result<crate::decision::DecisionResponse, String> {
        self.decide(request, abort).map_err(|error| error.message)
    }

    /// Schedule one debounced background ambient For you refresh (scored when a decision model is active,
    /// or fast local snapshot refresh otherwise).
    fn schedule_for_you_refresh(&self) {
        let mut state = self.inner.state.lock().unwrap();
        if state.shutting_down {
            return;
        }
        state.for_you_dirty = true;
        if state.for_you_refreshing {
            return;
        }
        state.for_you_refreshing = true;
        drop(state);

        let host = self.clone();
        std::thread::spawn(move || {
            let coalesce = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_millis(1200) };
            loop {
                std::thread::sleep(coalesce);
                {
                    let mut state = host.inner.state.lock().unwrap();
                    if state.shutting_down {
                        state.for_you_dirty = false;
                        state.for_you_refreshing = false;
                        return;
                    }
                    state.for_you_dirty = false;
                }
                let _ = host.refresh_for_you_cached(&Abort::new());
                host.announce();
                let mut state = host.inner.state.lock().unwrap();
                if !state.for_you_dirty || state.shutting_down {
                    state.for_you_refreshing = false;
                    return;
                }
            }
        });
    }

    /// Refresh For you over the current in-memory snapshots (no external source re-poll).
    fn refresh_for_you_cached(&self, abort: &Abort) -> crate::for_you::Snapshot {
        let documents = self.documents_dir();
        let inbox_items = self.inbox().map_or_else(Vec::new, |inbox| inbox.waiting().0);
        let sources = self.configured_sources();
        let has_decision = self.deciding().is_some();
        let ctx = crate::for_you::RefreshContext {
            documents: &documents,
            inbox_items: &inbox_items,
            sources: &sources,
            env: &self.inner.env,
            owner_home: &self.inner.owner_home,
            has_decision_model: has_decision,
        };
        let (snapshot, err) = self.inner.for_you.refresh(&ctx, &|req, a| self.decide_internal(req, a), abort);
        if let Some(error) = err {
            self.inner.logger.warn("for-you decision pass failed", json!({ "error": error }));
        }
        self.publish();
        snapshot
    }

    /// Force a fresh snapshot fetch across configured `sources` (bounded in parallel), then re-score For you.
    pub fn refresh_for_you(&self, abort: &Abort) -> crate::for_you::Snapshot {
        if let Some(control) = self.poll_control() {
            control.refresh_all(abort, Duration::from_secs(15));
        }
        let snapshot = self.refresh_for_you_cached(abort);
        self.announce();
        snapshot
    }

    /// Current For you snapshot; refreshes once on first read or runs a full source refresh when `force_refresh` is set.
    pub fn for_you(&self, force_refresh: bool, abort: &Abort) -> crate::for_you::Snapshot {
        if force_refresh {
            return self.refresh_for_you(abort);
        }
        let current = self.inner.for_you.snapshot();
        if current.updated_at.is_none() { self.refresh_for_you_cached(abort) } else { current }
    }

    /// Post a structured sub-agent, worker, or owner item into For you.
    pub fn post_for_you(&self, item: crate::for_you::PostedItem) -> crate::for_you::PostedItem {
        let saved = self.inner.for_you.post_item(item);
        if self.deciding().is_some() {
            self.schedule_for_you_refresh();
        } else {
            let _ = self.refresh_for_you_cached(&Abort::new());
        }
        self.announce();
        saved
    }

    /// Dismiss (or restore with `undo`) an item from For you.
    pub fn dismiss_for_you(&self, id: &str, undo: bool) -> bool {
        let changed = self.inner.for_you.dismiss(id, undo);
        if undo {
            let _ = self.refresh_for_you_cached(&Abort::new());
        } else {
            self.publish();
        }
        self.announce();
        changed
    }

    /// Snooze an item from For you for `hours` (or unsnooze with `undo: true`).
    pub fn snooze_for_you(&self, id: &str, hours: f64, undo: bool) -> (bool, Option<i64>) {
        if undo {
            let changed = self.inner.for_you.snooze(id, None);
            let _ = self.refresh_for_you_cached(&Abort::new());
            self.announce();
            (changed, None)
        } else {
            let until = crate::clock::now_ms().saturating_add((hours * 3_600_000.0).round() as i64);
            let changed = self.inner.for_you.snooze(id, Some(until));
            self.publish();
            self.announce();
            (changed, Some(until))
        }
    }

    /// Tick off an open Reminder item in `<Documents>/Reminders/<List>.md` and refresh For you.
    pub fn complete_for_you_reminder(&self, id: &str) -> Result<bool> {
        let ticked = crate::for_you::tick_reminder(&self.documents_dir(), id).map_err(GhostError::internal)?;
        if ticked {
            let _ = self.refresh_for_you_cached(&Abort::new());
            self.announce();
        }
        Ok(ticked)
    }

    /// Recent auto-executed and shadow-mode (`dryRun`) For you actions.
    pub fn for_you_actions(&self) -> Vec<crate::for_you::ActionEntry> {
        self.inner.for_you.action_log()
    }

    /// Execute a configured source action (`archive`, `spam`, `trash`, `block`) on a For you item.
    pub fn act_for_you(&self, id: &str, action: &str, abort: &Abort) -> Result<crate::for_you::ActionEntry> {
        let sources = self.configured_sources();
        let entry = self.inner.for_you.act(id, action, &sources, &self.inner.env, &self.inner.owner_home, abort).map_err(|err| match err {
            crate::for_you::ActError::NotFound(msg) => GhostError::new("not_found", msg, 404),
            crate::for_you::ActError::Unconfigured(msg) => GhostError::new("action_unconfigured", msg, 409),
            crate::for_you::ActError::Failed(msg) => GhostError::new("action_failed", msg, 502),
        })?;
        self.publish();
        self.announce();
        Ok(entry)
    }

    /// Reverse a logged For you action via `undo_<action>` (or dismiss a shadow proposal) and protect its sender.
    pub fn undo_for_you(&self, action_id: &str, abort: &Abort) -> Result<crate::for_you::ActionEntry> {
        let sources = self.configured_sources();
        let entry = self.inner.for_you.undo(action_id, &sources, &self.inner.env, &self.inner.owner_home, abort).map_err(|err| match err {
            crate::for_you::ActError::NotFound(msg) => GhostError::new("not_found", msg, 404),
            crate::for_you::ActError::Unconfigured(msg) => GhostError::new("undo_unavailable", msg, 409),
            crate::for_you::ActError::Failed(msg) => GhostError::new("action_failed", msg, 502),
        })?;
        if !entry.dry_run
            && let Some(control) = self.poll_control()
        {
            control.trigger(&entry.source);
        }
        self.publish();
        self.announce();
        Ok(entry)
    }

    /// Whose ghost this is and where (`identity.rs`).
    pub fn identity(&self) -> crate::identity::Identity {
        crate::identity::Identity::of(&self.inner.env, &self.inner.owner_home)
    }

    /// What an alert is headed: a phone may hold the ghosts of several machines.
    pub fn alert_title(&self) -> String {
        format!("Ghost on {}", self.identity().machine)
    }

    /// The requests to the model since ghostd started and their tokens, for `GET /api/ghost`.
    pub fn spent(&self) -> Value {
        let (passes, spent) = self.inner.state.lock().unwrap().spent;
        json!({ "requests": passes, "input": spent.input, "cacheRead": spent.cache_read, "cacheWrite": spent.cache_write, "output": spent.output, "cost": spent.cost })
    }

    /// Where the ghost's notes are, for `GET /api/ghost`.
    pub fn notes_path(&self) -> PathBuf {
        self.notes_dir()
    }

    /// Where the ghost's notes are (`notes.rs`): the `Notes` folder of the owner's documents.
    fn notes_dir(&self) -> PathBuf {
        crate::notes::dir(&crate::xdg::documents_dir(&self.inner.env, &self.inner.owner_home))
    }

    // ── Conversation events ────────────────────────────────────────────

    /// Hear every change to the conversation until `unsubscribe`; `close` is called at shutdown.
    pub fn subscribe(&self, listen: impl Fn(&Value) + Send + Sync + 'static, close: impl Fn() + Send + Sync + 'static) -> u64 {
        let mut state = self.inner.state.lock().unwrap();
        state.next_listener += 1;
        let id = state.next_listener;
        state.listeners.push(Listener { id, listen: Arc::new(listen), close: Arc::new(close) });
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        self.inner.state.lock().unwrap().listeners.retain(|listener| listener.id != id);
    }

    fn announce(&self) {
        self.publish();
        let event = json!({ "type": "conversation-updated", "updatedAt": clock::now_iso() });
        let listeners: Vec<_> = self.inner.state.lock().unwrap().listeners.iter().map(|listener| listener.listen.clone()).collect();
        for listen in listeners {
            listen(&event);
        }
    }

    /// Where the ghost says how it stands, for the widget in the desktop's bar (CONTRACTS.md "The widget"):
    /// `ghost/state.json` in the session's runtime directory. None where the daemon was given no such directory.
    fn state_path(&self) -> Option<PathBuf> {
        let runtime = self.inner.env.get("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty())?;
        Some(Path::new(runtime).join("ghost").join("state.json"))
    }

    /// Say how the ghost stands now: written whenever that changes, and again every half minute (`keep_saying`),
    /// so a file gone old tells of a daemon that is gone. Nothing of what was said is in it but an open question.
    fn publish(&self) {
        let Some(path) = self.state_path() else { return };
        if self.inner.state.lock().unwrap().shutting_down {
            return;
        }
        let conversation = self.conversation().unwrap_or(Value::Null);
        let model = crate::turn::model_json(self.answering());
        let model_order: Vec<&str> = self.model_order().into_iter().map(crate::quota::RuntimeKind::as_str).collect();
        let runtimes: Vec<Value> = self.runtimes().into_iter().map(|r| r.to_json()).collect();
        let decision_model = crate::turn::model_json(self.deciding());
        let doing = self.inner.state.lock().unwrap().doing.clone();
        let restart_needed = self.inner.running_source.as_ref().is_some_and(crate::running_source::replaced_since_start);
        let said = json!({
            "at": clock::now_ms() / 1000,
            "model": model,
            "modelOrder": model_order,
            "runtimes": runtimes,
            "decisionModel": decision_model,
            "running": conversation["running"] == true,
            "doing": doing,
            "question": conversation["question"],
            "unread": conversation["unread"] == true,
            "inbox": self.inbox().map_or(0, |inbox| inbox.count()),
            "forYou": self.inner.for_you.count(),
            "restartNeeded": restart_needed,
        });
        let _file = self.inner.state_file.lock().unwrap();
        if self.inner.state.lock().unwrap().shutting_down {
            return;
        }
        if let Some(dir) = path.parent() {
            let _ = crate::private_file::ensure_private_dir(dir);
        }
        let _ = crate::private_file::write_json_atomic(&path, &said);
    }

    /// What the running turn is doing, said at once.
    fn doing(&self, what: Option<String>) {
        self.inner.state.lock().unwrap().doing = what;
        self.publish();
    }

    /// A turn that failed leaves the ghost stuck on something the owner has to act on (no credit, no network, no
    /// model), and a red icon alone does not say what: the desktop's own notification says it, stays until it is dismissed, replaces the
    /// one before it, and summons the bar on a click. Nothing is said of a turn that worked, which the widget and
    /// the ring of light say, nor where the machine has no notifier.
    fn notify_failure(&self, reason: &str) {
        let Some(notifier) = self.inner.notifier.clone() else { return };
        // The notifier may read markup, and takes a word that starts with a dash for an option.
        let said = reason.split_whitespace().collect::<Vec<_>>().join(" ").replace('<', "\u{2039}").replace('>', "\u{203a}");
        let said = if said.starts_with('-') { format!("\u{2060}{said}") } else { said };
        let (env, logger) = (self.inner.env.clone(), self.inner.logger.clone());
        std::thread::spawn(move || {
            let sent = std::process::Command::new(&notifier)
                .args(["--app-name", "Ghost", "-g", "\u{f02a0}", "-u", "critical", "--sticky", "-r", FAILURE_NOTICE])
                .args(["Your ghost is stuck", text::prefix(&said, 400)])
                .args(["--exec", "ghost-bar"])
                .env_clear()
                .envs(env.iter())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if !sent.is_ok_and(|status| status.success()) {
                logger.warn("a failed turn was not notified on the desktop", json!({ "notifier": notifier.display().to_string() }));
            }
        });
    }

    /// What the ghost is thinking or writing, for the widget: the last line of it so far, said at most about once
    /// a second, since the words arrive many times that often and each telling writes the state file.
    fn doing_words(&self, what: &str, so_far: &str, told: &mut Option<std::time::Instant>) {
        if told.is_some_and(|at| at.elapsed() < DOING_EVERY) {
            return;
        }
        let Some(line) = so_far.lines().rev().map(str::trim).find(|line| !line.is_empty()) else { return };
        *told = Some(std::time::Instant::now());
        self.doing(Some(format!("{what}: {}", text::suffix(line, 200))));
    }

    /// Warm an existing `agy acp` session in the background so tier, context window, and models populate immediately.
    pub fn warm_answerer(&self) {
        let Some(answerer) = self.inner.answerer.clone() else { return };
        let host = self.clone();
        std::thread::spawn(move || {
            let Ok(persona) = host.render_persona() else { return };
            answerer.warm_session(&host.dir(), &persona);
            host.publish();
        });
    }

    /// Say how the ghost stands every half minute until the host shuts down, on a thread of its own.
    pub fn keep_saying(&self) {
        if self.state_path().is_none() {
            return;
        }
        let host = self.clone();
        std::thread::spawn(move || {
            loop {
                if host.inner.for_you.has_expired_snoozes() {
                    host.schedule_for_you_refresh();
                }
                host.publish();
                let state = host.inner.state.lock().unwrap();
                let (state, _) = host.inner.wake.wait_timeout_while(state, Duration::from_secs(30), |state| !state.shutting_down).unwrap();
                if state.shutting_down {
                    return;
                }
            }
        });
    }

    // ── Persona ───────────────────────────────────────────────────────

    /// The ghost's whole system prompt: its instructions and the stable policy sections.
    /// Rendered before every pass, so instructions the ghost (or the owner)
    /// rewrote is who it is on the next one; the same bytes while nothing
    /// changed, so the model's server reads none of it twice.
    fn render_persona(&self) -> Result<String> {
        let ghost = &self.inner.ghost;
        let instructions = ghost.read_instructions(true)?;
        let documents = crate::xdg::documents_dir(&self.inner.env, &self.inner.owner_home);
        let first_meeting = is_seeded_instructions(instructions.as_deref());
        let mut sections = stable_policy_sections(&documents, first_meeting);
        sections.push(render_decision_model_section(self.deciding().as_ref()));
        Ok(build_ghost_system_prompt(&GhostSystemPromptInput {
            instructions: instructions.as_deref(),
            home_dir: ghost.dir(),
            extra_sections: &sections,
        }))
    }

    // ── Turns ─────────────────────────────────────────────────────────

    /// Take the conversation for one turn, or refuse: it is busy, being deleted, or the daemon is stopping.
    pub fn admit_turn(&self, prompt: &str) -> Result<TurnAdmission> {
        let command = owner_command(prompt);
        let abort = Abort::new();
        let mut state = self.inner.state.lock().unwrap();
        if state.shutting_down {
            return Err(GhostError::new("shutting_down", "ghostd is shutting down.", 503));
        }
        if state.admission.is_some() || state.reserved {
            return Err(GhostError::new("conversation_busy", "The ghost is already answering.", 409));
        }
        if command.as_ref().is_some_and(|command| command.command.is_empty()) {
            return Err(GhostError::invalid("Write a command after ! or !!."));
        }
        state.admission = Some(abort.clone());
        Ok(TurnAdmission { host: self.clone(), prompt: prompt.to_string(), command, abort, active: true })
    }

    fn run_admitted(&self, prompt: &str, command: Option<&OwnerCommand>, emit: &Emit, abort: &Abort) -> Result<Value> {
        let dir = self.dir();
        if !log_path(&dir).exists() {
            self.append_entries(&[new_conversation_entry(clock::now_ms())])?;
        }
        emit(json!({ "type": "start" }));
        if let Some(command) = command {
            self.announce();
            return self.run_owner_command(command, emit, abort);
        }
        self.inner.state.lock().unwrap().live = Some(LiveTurn { follow_ups: Vec::new(), emit: emit.clone(), question: None });
        let outcome = self.run_passes(prompt, emit, abort);
        self.inner.state.lock().unwrap().live = None;
        let terminal = outcome.unwrap_or_else(|error| {
            self.inner.logger.error("turn failed", json!({ "error": error.message }));
            error_event(if abort.is_aborted() { "aborted" } else { "error" }, &error.message)
        });
        Ok(terminal)
    }

    fn queued(&self) -> usize {
        self.inner.state.lock().unwrap().live.as_ref().map_or(0, |turn| turn.follow_ups.len())
    }

    /// Collect any owner `!command` outputs recorded since the previous assistant reply so `agy` sees them.
    fn pending_owner_commands(&self) -> String {
        let Ok((entries, _)) = self.cached_log() else { return String::new() };
        let start = entries.iter().rposition(|e| matches!(e, LogEntry::Assistant { .. })).map_or(0, |at| at + 1);
        let mut parts = Vec::new();
        for entry in &entries[start..] {
            if let LogEntry::Command { command, output, excluded: false, .. } = entry {
                parts.push(format!("I ran this myself:\n$ {command}\n{output}"));
            }
        }
        parts.join("\n\n")
    }

    /// Collect prior conversation history (excluding any pending `!command` outputs already packed into the
    /// current pass's prompt) so local-model passes replay full history cleanly without duplication.
    fn prior_history(&self) -> Vec<Value> {
        let Ok((entries, _)) = self.cached_log() else { return Vec::new() };
        let last_assistant_end = entries.iter().rposition(|e| matches!(e, LogEntry::Assistant { .. })).map_or(0, |at| at + 1);
        let mut prior = Vec::with_capacity(entries.len());
        prior.extend_from_slice(&entries[..last_assistant_end]);
        for entry in &entries[last_assistant_end..] {
            if !matches!(entry, LogEntry::Command { excluded: false, .. }) {
                prior.push(entry.clone());
            }
        }
        crate::turn::conversation_messages(&prior, &self.dir())
    }

    /// The passes of one turn: the prompt, then each queued follow-up.
    fn run_passes(&self, prompt: &str, emit: &Emit, abort: &Abort) -> Result<Value> {
        let mut blocks = 0usize;
        let mut terminal = json!({ "type": "done" });
        let mut next: Option<(String, Option<Origin>)> = Some((prompt.to_string(), None));
        while let Some((text, origin)) = next.take() {
            if abort.is_aborted() {
                break;
            }
            let history = if self.inner.answerer.as_ref().is_some_and(|a| a.needs_history()) { self.prior_history() } else { Vec::new() };
            let commands_prefix = self.pending_owner_commands();
            // With the owner's own message the ghost is handed curated For you context when a decision model is
            // active (filtering inbox arrivals, polled sources, Reminders, recent Notes snippets, and posted items),
            // falling back to raw `<inbox>` when no decision model is available or the filter fails.
            let mut arrived_prefix: Option<String> = None;
            if origin.is_none() {
                let (taken_inbox, more_inbox) = self.inbox().map(|inbox| inbox.take_items()).unwrap_or_default();
                let remaining_inbox = self.inbox().map_or_else(Vec::new, |inbox| inbox.waiting().0);
                let curated = self.inner.for_you.select_for_turn(
                    &text,
                    &self.documents_dir(),
                    &taken_inbox,
                    &remaining_inbox,
                    self.deciding().is_some(),
                    &|req, a| self.decide_internal(req, a),
                    abort,
                );
                let arrived = match curated {
                    Some(block) if !block.is_empty() => Some(block),
                    Some(_) => None,
                    None => crate::inbox::Inbox::format_handed(&taken_inbox, more_inbox),
                };
                if let Some(arrived) = arrived {
                    self.append_entries(&[LogEntry::user(arrived.clone(), Some(Origin::Inbox))])?;
                    arrived_prefix = Some(arrived);
                }
            }
            self.append_entries(&[LogEntry::user(text.clone(), origin)])?;
            // Other clients learn the turn is running with its prompt already readable.
            self.announce();

            let mut pass_parts = Vec::new();
            if !commands_prefix.is_empty() {
                pass_parts.push(commands_prefix);
            }
            if let Some(arrived) = arrived_prefix {
                pass_parts.push(arrived);
            }
            pass_parts.push(text.clone());
            let pass_prompt = pass_parts.join("\n\n");

            let failure = self.run_turn_on_model(&pass_prompt, history, emit, &mut blocks, abort)?;
            // A failed pass ends the turn only when nothing is queued behind it:
            // the owner's follow-ups were accepted and still run.
            let failed = failure.is_some();
            terminal = failure.unwrap_or_else(|| json!({ "type": "done" }));
            if failed && (abort.is_aborted() || self.queued() == 0) {
                break;
            }
            let follow_up = {
                let mut state = self.inner.state.lock().unwrap();
                state.live.as_mut().filter(|turn| !turn.follow_ups.is_empty()).map(|turn| (turn.follow_ups.remove(0), turn.follow_ups.clone()))
            };
            if let Some((text, waiting)) = follow_up {
                emit(json!({ "type": "queue", "followUp": waiting }));
                emit(json!({ "type": "owner_message", "text": text }));
                next = Some((text, Some(Origin::FollowUp)));
            }
        }
        if abort.is_aborted() && terminal["type"] == "done" {
            terminal = error_event("aborted", "Turn aborted.");
        }
        Ok(terminal)
    }

    /// What the pass looked at, as the answer's last part and an event of its own: the items its commands showed
    /// (`sources.rs`), sorted into those the answer has cards for and the rest.
    fn add_sources(&self, content: &mut Vec<AssistantPart>, emit: &Emit) {
        let (mut commands, mut read_paths, mut changed, mut answer, mut printed) = (Vec::new(), Vec::new(), Vec::new(), String::new(), Vec::new());
        for part in content.iter() {
            match part {
                AssistantPart::ToolCall { name, arguments, output, .. } => {
                    if let Some(command) = arguments["command"].as_str() {
                        commands.push(command);
                        printed.extend(crate::sources::printed(command, output.as_deref().unwrap_or_default()));
                    }
                    if name == "read_file"
                        && let Some(path) =
                            arguments["Path"].as_str().or_else(|| arguments["path"].as_str()).or_else(|| arguments["file_path"].as_str())
                    {
                        read_paths.push(path);
                    }
                }
                AssistantPart::Change { path, .. } => changed.push(path.as_str()),
                AssistantPart::Text { text } => {
                    answer.push_str(text);
                    answer.push('\n');
                }
                _ => {}
            }
        }
        let documents = crate::xdg::documents_dir(&self.inner.env, &self.inner.owner_home);
        let mut all = crate::sources::said(&self.dir());
        // An app that says its items itself is not read a second time from what it printed.
        printed.retain(|item| !all.iter().any(|said| said.app == item.app));
        all.extend(printed);
        all.extend(crate::sources::named(&commands, &documents, &self.inner.owner_home, &changed));
        all.extend(crate::sources::files(read_paths, &documents, &self.inner.owner_home, &changed));
        let (cited, also) = crate::sources::chosen(all, &answer);
        if cited.is_empty() && also.is_empty() {
            return;
        }
        let part = AssistantPart::Sources { cited, also };
        emit(part.to_json());
        content.push(part);
    }

    /// What a turn would be answered by now; None, nothing here can answer one.
    pub fn answering(&self) -> Option<Answering> {
        self.inner.answerer.as_ref()?.answering()
    }

    /// The owner's choice of model (`None` for automatic default), from the next pass on.
    pub fn choose_model(&self, named: Option<String>) {
        if let Some(answerer) = &self.inner.answerer {
            answerer.choose_model(named);
        }
        self.announce();
    }

    /// Effective fallback runtime priority order for automatic default mode.
    pub fn model_order(&self) -> Vec<crate::quota::RuntimeKind> {
        self.inner.answerer.as_ref().map_or_else(|| crate::quota::DEFAULT_ORDER.to_vec(), |a| a.model_order())
    }

    /// Update the fallback runtime priority order (`None` restores default `local → agy → claude → codex`).
    pub fn choose_model_order(&self, order: Option<Vec<crate::quota::RuntimeKind>>) {
        if let Some(answerer) = &self.inner.answerer {
            answerer.choose_model_order(order);
        }
        self.announce();
    }

    /// Availability and quota summaries for runtimes in `model_order` order.
    pub fn runtimes(&self) -> Vec<crate::quota::RuntimeSummary> {
        self.inner.answerer.as_ref().map_or_else(Vec::new, |a| a.runtimes())
    }

    /// What decision model would classify requests now; None, none is available.
    pub fn deciding(&self) -> Option<Answering> {
        self.inner.answerer.as_ref()?.deciding()
    }

    /// The owner's choice of decision model (`None` for local auto, or `Some("<provider>/<model>")`).
    pub fn choose_decision(&self, named: Option<String>) {
        if let Some(answerer) = &self.inner.answerer {
            answerer.choose_decision(named);
        }
        self.announce();
        self.schedule_for_you_refresh();
    }

    /// Run a decision-model classification without taking conversation admission (so a running turn can call it).
    pub fn decide(&self, request: &crate::decision::DecisionRequest, abort: &Abort) -> Result<crate::decision::DecisionResponse> {
        let Some(answerer) = self.inner.answerer.as_ref() else {
            return Err(GhostError::new("no_decision_model", crate::decision::NO_DECISION_MODEL, 409));
        };
        let response = answerer.decide(request, abort).map_err(|error| {
            if error == crate::decision::NO_DECISION_MODEL {
                GhostError::new("no_decision_model", error, 409)
            } else {
                GhostError::new("decision_failed", error, 502)
            }
        })?;
        let requests = u64::try_from(response.results.len()).unwrap_or(0);
        if requests > 0 {
            let usage = response.usage;
            let mut state = self.inner.state.lock().unwrap();
            let (passes, spent) = &mut state.spent;
            *passes += requests;
            spent.input += usage.input;
            spent.cache_read += usage.cache_read;
            spent.cache_write += usage.cache_write;
            spent.output += usage.output;
            spent.cost += usage.cost;
            drop(state);
            self.inner.logger.info(
                "a request to the decision model",
                json!({ "model": response.model, "items": requests, "input": usage.input, "cacheRead": usage.cache_read, "output": usage.output, "cost": usage.cost }),
            );
        }
        Ok(response)
    }

    /// Run one prompt on the resolved model (local or `agy`), streaming events to `emit` and logging the reply.
    fn run_turn_on_model(&self, prompt: &str, history: Vec<Value>, emit: &Emit, blocks: &mut usize, abort: &Abort) -> Result<Option<Value>> {
        if self.inner.answerer.is_none() {
            return Ok(Some(error_event("error", NO_MODEL)));
        }
        emit(json!({ "type": "pass" }));
        let host = self.clone();
        let elicit_emit = emit.clone();
        let elicit_abort = abort.clone();
        let elicit: crate::turn::Elicit = Arc::new(move |question| host.wait_for_answer(question, &elicit_emit, &elicit_abort));
        let mut result = self.run_pass(prompt.to_string(), history, emit, blocks, abort, elicit)?;
        self.add_sources(&mut result.content, emit);
        self.append_entries(&[LogEntry::Assistant { at: clock::now_iso(), content: result.content, error: result.error.clone() }])?;
        Ok(result.error.map(|message| error_event(if result.aborted { "aborted" } else { "error" }, &message)))
    }

    /// One pass on what answers turns, streamed to `emit`; `elicit` handles live `ask_question` prompts.
    fn run_pass(
        &self,
        prompt: String,
        history: Vec<Value>,
        emit: &Emit,
        blocks: &mut usize,
        abort: &Abort,
        elicit: crate::turn::Elicit,
    ) -> Result<PassResult> {
        let Some(answerer) = self.inner.answerer.as_ref() else { return Err(GhostError::new("no_model", NO_MODEL, 409)) };
        let dir = self.dir();
        let persona = self.render_persona()?;
        let cwd = dir.to_string_lossy().into_owned();

        let mut content: Vec<AssistantPart> = Vec::new();
        let mut tools: HashMap<String, (String, usize)> = HashMap::new();
        // The text block streaming now and its logged part, the last one while it is open,
        // so a block key reused after a tool call logs a new part, as the stream shows.
        struct Open {
            key: String,
            index: usize,
            part: usize,
            text: String,
        }
        let mut open: Option<Open> = None;
        let mut error: Option<String> = None;
        let mut thought_block: Option<String> = None;
        // The reasoning part being written, while nothing has followed it.
        let mut thinking: Option<usize> = None;
        // When the widget was last told what the ghost is thinking or writing: words arrive faster than they are worth saying.
        let mut told: Option<std::time::Instant> = None;
        fn close_block(open: &mut Option<Open>, content: &mut [AssistantPart], emit: &Emit) {
            if let Some(block) = open.take() {
                emit(json!({ "type": "text_end", "contentIndex": block.index, "content": block.text }));
                content[block.part] = AssistantPart::text(block.text);
            }
        }
        let mut on_event = |event: PassEvent| match event {
            // Reasoning streams and is logged where it happened: before the text or the call it led to.
            PassEvent::Thinking { block, delta } => {
                if delta.is_empty() {
                    return;
                }
                let new_block = thought_block.as_ref().is_some_and(|previous| *previous != block);
                let delta = if new_block { format!("\n{delta}") } else { delta };
                // "Loading the local model…" and "Retrying, 2 of 3: …" are notices, not reasoning: they are not
                // logged, and they are what the ghost is doing while they stand.
                if block == "load" {
                    self.doing(Some(text::prefix(delta.trim(), 200).to_string()));
                } else {
                    close_block(&mut open, &mut content, emit);
                    match thinking.and_then(|part| content.get_mut(part)) {
                        Some(AssistantPart::Thinking { text }) => text.push_str(&delta),
                        _ => {
                            thinking = Some(content.len());
                            content.push(AssistantPart::Thinking { text: delta.trim_start_matches('\n').to_string() });
                        }
                    }
                    if let Some(AssistantPart::Thinking { text }) = thinking.and_then(|part| content.get(part)) {
                        self.doing_words("Thinking", text, &mut told);
                    }
                }
                emit(json!({ "type": "thinking", "delta": delta }));
                thought_block = Some(block);
            }
            PassEvent::Text { block, delta } => {
                if delta.is_empty() {
                    return;
                }
                if open.as_ref().is_none_or(|current| current.key != block) {
                    close_block(&mut open, &mut content, emit);
                    thinking = None;
                    let index = *blocks;
                    *blocks += 1;
                    open = Some(Open { key: block, index, part: content.len(), text: String::new() });
                    content.push(AssistantPart::text(""));
                    emit(json!({ "type": "text_start", "contentIndex": index }));
                }
                let current = open.as_mut().expect("just opened");
                current.text.push_str(&delta);
                self.doing_words("Writing", &current.text, &mut told);
                emit(json!({ "type": "text_delta", "contentIndex": current.index, "delta": delta }));
            }
            PassEvent::ToolStart { id: tool, name, args } => {
                if tools.contains_key(&tool) {
                    return;
                }
                close_block(&mut open, &mut content, emit);
                thinking = None;
                tools.insert(tool.clone(), (name.clone(), content.len()));
                // The widget in the desktop's bar says what the ghost is doing: the call's description, or that it asks.
                self.doing(Some(text::prefix(&crate::turn::call_shown(&name, &args), 200).to_string()));
                content.push(AssistantPart::ToolCall { id: tool.clone(), name: name.clone(), arguments: args.clone(), failed: false, output: None });
                emit(json!({ "type": "tool_execution_start", "id": tool, "toolName": name, "arguments": args, "cwd": cwd }));
            }
            PassEvent::ToolUpdate { id: tool, output } => {
                if let Some(summary) = tail(&output).filter(|_| tools.contains_key(&tool)) {
                    emit(json!({ "type": "tool_execution_update", "id": tool, "summary": summary }));
                }
            }
            PassEvent::ToolEnd { id: tool, is_error, output } => {
                let Some((name, part)) = tools.get(&tool).cloned() else { return };
                self.doing(None);
                let mut event = json!({ "type": "tool_execution_end", "id": tool, "toolName": name, "isError": is_error });
                if let Some(summary) = tail(&output) {
                    event["summary"] = json!(summary);
                }
                // The whole of what the call returned, as the model is given it.
                event["output"] = json!(output);
                if let AssistantPart::ToolCall { failed, output: logged, .. } = &mut content[part] {
                    *failed = is_error;
                    *logged = Some(output);
                }
                emit(event);
                // What the command did to the owner's documents and the ghost's own is shown where it happened: the
                // lines added and removed, under the document's name, which opens it. Skip walking `Documents/`
                // after strictly read-only tools.
                let changes = if matches!(
                    name.as_str(),
                    "question"
                        | "ask_question"
                        | "update_steps"
                        | "read_file"
                        | "search_web"
                        | "Grep"
                        | "Glob"
                        | "WebFetch"
                        | "LSP"
                        | "ToolSearch"
                        | "Skill"
                        | "Monitor"
                        | "McpTaskCheck"
                        | "EnterPlanMode"
                        | "ExitPlanMode"
                        | "sleep"
                        | "review_mode"
                        | "manage_task"
                        | "manage_subagents"
                        | "send_message"
                        | "define_subagent"
                        | "schedule"
                ) {
                    Vec::new()
                } else {
                    self.inner.watch.lock().unwrap().as_mut().map(crate::changes::Watch::changed).unwrap_or_default()
                };
                for change in changes {
                    close_block(&mut open, &mut content, emit);
                    let index = *blocks;
                    *blocks += 1;
                    emit(json!({ "type": "text_start", "contentIndex": index }));
                    emit(json!({ "type": "text_delta", "contentIndex": index, "delta": change.text }));
                    emit(json!({ "type": "text_end", "contentIndex": index, "content": change.text }));
                    content.push(AssistantPart::Change {
                        text: change.text,
                        path: change.path.to_string_lossy().into_owned(),
                        added: change.added,
                        removed: change.removed,
                    });
                }
            }
            PassEvent::Usage(usage) => {
                let mut state = self.inner.state.lock().unwrap();
                let (passes, spent) = &mut state.spent;
                *passes += 1;
                spent.input += usage.input;
                spent.cache_read += usage.cache_read;
                spent.cache_write += usage.cache_write;
                spent.output += usage.output;
                spent.cost += usage.cost;
                drop(state);
                self.inner.logger.info(
                    "a request to the model",
                    json!({ "input": usage.input, "cacheRead": usage.cache_read, "cacheWrite": usage.cache_write, "output": usage.output, "cost": usage.cost }),
                );
            }
        };

        // The documents as they stand before the pass: what changed while none ran was not the ghost's doing.
        {
            let mut watch = self.inner.watch.lock().unwrap();
            match watch.as_mut() {
                Some(watch) => watch.settle(),
                None => {
                    let documents = crate::xdg::documents_dir(&self.inner.env, &self.inner.owner_home);
                    *watch = Some(crate::changes::Watch::new(vec![(documents, String::new())]));
                }
            }
        }
        let mut env = self.inner.env.clone();
        // A turn's commands are told where to say what they showed (`sources.rs`).
        crate::sources::start(&dir);
        env.insert(crate::sources::VARIABLE.to_string(), crate::sources::file(&dir).to_string_lossy().into_owned());
        let input = PassInput { prompt, history, persona, cwd: dir.clone(), env, abort: abort.clone(), elicit };
        let outcome = answerer.turn(&input, &mut on_event);
        if let Err(failure) = outcome
            && !abort.is_aborted()
        {
            error = Some(failure);
        }
        close_block(&mut open, &mut content, emit);
        if abort.is_aborted() {
            return Ok(PassResult { content, error: Some("Turn aborted.".to_string()), aborted: true });
        }
        Ok(PassResult { content, error, aborted: false })
    }

    /// The owner's devices that get an alert when a turn ends (CONTRACTS.md "Push alerts").
    pub fn push(&self) -> &Arc<crate::push::Push> {
        &self.inner.push
    }

    /// Alert the owner's devices that a turn ended (CONTRACTS.md "Push alerts"). A cancelled turn alerts no one.
    fn alert(&self, terminal: &Value, abort: &Abort) {
        let failed = terminal["type"] == "error";
        let push = &self.inner.push;
        if abort.is_aborted() || (failed && terminal["reason"] == "aborted") {
            return;
        }
        if failed {
            self.notify_failure(terminal["errorMessage"].as_str().unwrap_or_default());
        }
        push.notify_with(|| {
            let text = if failed {
                terminal["errorMessage"].as_str().unwrap_or("").to_string()
            } else {
                let entries = self.cached_log().map(|(entries, _)| entries).unwrap_or_default();
                match entries.iter().rev().find(|entry| matches!(entry, LogEntry::Assistant { .. } | LogEntry::Command { .. })) {
                    Some(LogEntry::Assistant { content, .. }) => {
                        let texts: Vec<&str> = content
                            .iter()
                            .filter_map(|part| if let AssistantPart::Text { text } = part { Some(text.as_str()) } else { None })
                            .collect();
                        texts.join("\n")
                    }
                    Some(LogEntry::Command { output, .. }) => output.clone(),
                    _ => String::new(),
                }
            };
            let url = self.inner.app_url.as_ref().and_then(|link| link());
            let excerpt = text.split_whitespace().collect::<Vec<_>>().join(" ");
            // What the app's service worker shows.
            let body = if failed { format!("Failed: {}", text::prefix(&excerpt, 280)) } else { text::prefix(&excerpt, 280).to_string() };
            json!({ "title": self.alert_title(), "body": body, "url": url })
        });
    }

    /// The owner's `!command` (or `!!command`, kept from the ghost), run in the
    /// owner home and recorded in the log; its output reaches the ghost with
    /// its next prompt.
    fn run_owner_command(&self, command: &OwnerCommand, emit: &Emit, abort: &Abort) -> Result<Value> {
        let tool_id = format!("bash-{}", crate::random::base36(clock::now_ms() as u64));
        let home = &self.inner.owner_home;
        emit(
            json!({ "type": "tool_execution_start", "id": tool_id, "toolName": "bash", "arguments": { "command": command.command }, "cwd": home.to_string_lossy() }),
        );
        // The log keeps the last 100 KB; a chatty command is trimmed in batches,
        // and the card's summary is sent at most every 100 ms, not per line.
        let mut output = String::new();
        let mut due: Option<Instant> = None;
        let exit = run_process(
            ProcessOptions {
                argv: &["bash", "-c", &command.command],
                cwd: home,
                env: &self.inner.env,
                abort,
                timeout: None,
                stdin: None,
                merge_stderr: false,
                tick: true,
            },
            |chunk| {
                if !chunk.is_empty() {
                    output.push_str(chunk);
                    if output.len() > 200_000 {
                        output = text::suffix(&output, 100_000).to_string();
                    }
                    due.get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
                }
                if due.is_some_and(|at| Instant::now() >= at) {
                    due = None;
                    let mut update = json!({ "type": "tool_execution_update", "id": tool_id });
                    if let Some(summary) = tail(text::suffix(&output, 4 * TOOL_SUMMARY_MAX)) {
                        update["summary"] = json!(summary);
                    }
                    emit(update);
                }
            },
        );
        output = text::suffix(&output, 100_000).to_string();
        output.push_str(&exit.stderr);
        if let Some(error) = &exit.spawn_error {
            output.push_str(error);
        }
        let ended = match (exit.code, exit.signal) {
            (Some(code), _) => code.to_string(),
            (None, Some(signal)) => signal_name(signal),
            (None, None) => "null".to_string(),
        };
        emit(
            json!({ "type": "tool_execution_end", "id": tool_id, "toolName": "bash", "isError": exit.code != Some(0), "summary": tail(&output).unwrap_or_else(|| format!("Exit {ended}")) }),
        );
        self.append_entries(&[LogEntry::Command {
            at: clock::now_iso(),
            command: command.command.clone(),
            output,
            exit_code: exit.code,
            excluded: command.excluded,
        }])?;
        Ok(if abort.is_aborted() { error_event("aborted", "Command aborted.") } else { json!({ "type": "done" }) })
    }

    /// `{ streaming, followUp }`: whether a turn is running, and what waits behind it.
    pub fn queued_messages(&self) -> Value {
        let state = self.inner.state.lock().unwrap();
        let turn = state.live.as_ref();
        json!({ "streaming": turn.is_some(), "followUp": turn.map(|turn| turn.follow_ups.clone()).unwrap_or_default() })
    }

    /// Abort the running turn or owner command (its stream ends `aborted`).
    pub fn stop_turn(&self) -> Result<()> {
        let abort = self.inner.state.lock().unwrap().admission.clone();
        match abort {
            Some(abort) => {
                abort.abort();
                Ok(())
            }
            None => Err(GhostError::new("conversation_not_streaming", "No turn is running.", 409)),
        }
    }

    /// Queue text for after the current pass, which takes no input mid-run.
    pub fn queue_message(&self, text: &str) -> Result<Value> {
        let (emit, waiting) = {
            let mut state = self.inner.state.lock().unwrap();
            // A running `!command` has no passes to queue after.
            let busy = state.admission.is_some();
            let Some(turn) = state.live.as_mut() else {
                return Err(if busy {
                    GhostError::new("conversation_busy", "An owner command is running; send this when it ends.", 409)
                } else {
                    GhostError::new("conversation_not_streaming", "No turn is running; send a normal message instead.", 409)
                });
            };
            turn.follow_ups.push(text.to_string());
            (turn.emit.clone(), turn.follow_ups.clone())
        };
        emit(json!({ "type": "queue", "followUp": waiting }));
        Ok(self.queued_messages())
    }

    // ── The conversation's state ──────────────────────────────────────

    /// The conversation at a glance: `{ preview, updatedAt, messageCount,
    /// unread, running, question }`. Before anything is said it has no
    /// preview and no time.
    pub fn conversation(&self) -> Result<Value> {
        let dir = self.dir();
        // An owner command logs when it ends, so a running one shows before anything is logged.
        let (running, question) = {
            let state = self.inner.state.lock().unwrap();
            (state.admission.is_some(), state.live.as_ref().and_then(|turn| turn.question.as_ref()).map(|pending| pending.question.to_json()))
        };
        let (_, log) = self.cached_log()?;
        let updated_at = log.active_at.filter(|_| log.message_count > 0);
        let unread = updated_at.as_ref().is_some_and(|updated_at| read_read_at(&dir).is_none_or(|read_at| *updated_at > read_at));
        Ok(json!({
            "preview": log.preview,
            "updatedAt": updated_at,
            "messageCount": log.message_count,
            "unread": unread,
            "running": running,
            "question": question,
        }))
    }

    /// The sidecars and a handoff are written beside a log, never into a directory that has none.
    fn require_conversation(&self) -> Result<()> {
        if !log_path(&self.dir()).exists() {
            return Err(GhostError::not_found("There is no conversation yet."));
        }
        Ok(())
    }

    /// Present a live ACP `ask_question` elicitation to all clients and block until answered or aborted.
    fn wait_for_answer(&self, question: OwnerQuestion, emit: &Emit, abort: &Abort) -> ElicitationReply {
        if abort.is_aborted() {
            return ElicitationReply::Cancel;
        }
        let reply = Arc::new((Mutex::new(None::<ElicitationReply>), Condvar::new()));
        {
            let mut state = self.inner.state.lock().unwrap();
            let Some(live) = state.live.as_mut() else { return ElicitationReply::Cancel };
            live.question = Some(PendingQuestion { question: question.clone(), reply: reply.clone() });
            state.doing = Some("Asking you".to_string());
        }
        self.announce();
        emit(json!({ "type": "question", "question": question.to_json() }));

        let cancel_reply = reply.clone();
        let _abort_guard = abort.on_abort(move || {
            let mut slot = cancel_reply.0.lock().unwrap();
            if slot.is_none() {
                *slot = Some(ElicitationReply::Cancel);
                cancel_reply.1.notify_all();
            }
        });

        let answer = {
            let mut slot = reply.0.lock().unwrap();
            while slot.is_none() {
                if abort.is_aborted() {
                    *slot = Some(ElicitationReply::Cancel);
                    break;
                }
                slot = reply.1.wait(slot).unwrap();
            }
            slot.take().unwrap_or(ElicitationReply::Cancel)
        };

        {
            let mut state = self.inner.state.lock().unwrap();
            if let Some(live) = state.live.as_mut()
                && live.question.as_ref().is_some_and(|p| p.question.id == question.id)
            {
                live.question = None;
            }
            if state.doing.as_deref() == Some("Asking you") {
                state.doing = None;
            }
        }
        self.announce();
        match &answer {
            ElicitationReply::Accept { summary, .. } => emit(json!({ "type": "question_answered", "id": question.id, "summary": summary })),
            ElicitationReply::Cancel => emit(json!({ "type": "question_answered", "id": question.id, "cancelled": true })),
        }
        answer
    }

    /// Answer or cancel the active mid-turn `ask_question` elicitation (`POST /api/conversation/answer`).
    pub fn answer_question(&self, body: &Map<String, Value>) -> Result<Value> {
        let (question, reply) = {
            let state = self.inner.state.lock().unwrap();
            let Some(pending) = state.live.as_ref().and_then(|turn| turn.question.as_ref()) else {
                return Err(GhostError::new("no_open_question", "No question is waiting for an answer.", 409));
            };
            if let Some(wanted_id) = body.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                && wanted_id != pending.question.id
            {
                return Err(GhostError::new("no_open_question", "That question is no longer open.", 409));
            }
            (pending.question.clone(), pending.reply.clone())
        };
        let resolved = question.resolve_answer(body).map_err(GhostError::invalid)?;
        let response = match &resolved {
            ElicitationReply::Accept { summary, .. } => json!({ "ok": true, "id": question.id, "summary": summary }),
            ElicitationReply::Cancel => json!({ "ok": true, "id": question.id, "cancelled": true }),
        };
        {
            let mut slot = reply.0.lock().unwrap();
            if slot.is_some() {
                return Err(GhostError::new("no_open_question", "That question was already answered.", 409));
            }
            *slot = Some(resolved);
            reply.1.notify_all();
        }
        Ok(response)
    }

    /// Mark the conversation read up to `opened_at`; a read time never moves back.
    pub fn mark_read(&self, opened_at_ms: i64) -> Result<String> {
        self.require_conversation()?;
        let dir = self.dir();
        let mut read_at = clock::iso(opened_at_ms);
        {
            let _writing = self.inner.read_mark.lock().unwrap();
            if let Some(earlier) = read_read_at(&dir).filter(|earlier| *earlier > read_at) {
                read_at = earlier;
            }
            write_read_at(&dir, &read_at)?;
        }
        self.announce();
        Ok(read_at)
    }

    /// Store an image in the conversation directory, which need not hold a turn yet.
    pub fn save_attachment(&self, bytes: &[u8]) -> Result<String> {
        save_attachment(&self.dir(), bytes)
    }

    pub fn read_attachment(&self, name: &str) -> Result<Attachment> {
        read_attachment(&self.dir(), name)
    }

    /// `{ messages, total, truncated }`: one page of the renderable history,
    /// `limit` messages (the default when None, at least one, at most the
    /// maximum) from the `offset`th.
    pub fn read_transcript(&self, limit: Option<usize>, offset: Option<usize>) -> Result<Value> {
        let limit = limit.unwrap_or(DEFAULT_TRANSCRIPT_LIMIT).clamp(1, MAX_TRANSCRIPT_LIMIT);
        let (entries, _) = self.cached_log()?;
        let page = transcript_page(&entries, offset.unwrap_or(0), limit);
        Ok(json!({
            "messages": page.messages.iter().map(|message| message.to_json()).collect::<Vec<_>>(),
            "total": page.total,
            "truncated": page.messages.len() < page.total,
        }))
    }

    /// Start over: move the conversation directory, log, attachments, sidecars
    /// and all, to recoverable Trash. The next message makes a new one.
    pub fn delete_conversation(&self) -> Result<()> {
        self.require_conversation()?;
        {
            let mut state = self.inner.state.lock().unwrap();
            if state.admission.is_some() || state.reserved {
                return Err(GhostError::new("conversation_busy", "Wait for the running turn to finish before starting over.", 409));
            }
            state.reserved = true;
        }
        struct ResetReserved<'a>(&'a Mutex<State>);
        impl Drop for ResetReserved<'_> {
            fn drop(&mut self) {
                self.0.lock().unwrap().reserved = false;
            }
        }
        let _reserved = ResetReserved(&self.inner.state);
        if let Some(answerer) = &self.inner.answerer {
            answerer.reset_session();
        }
        // The environment `gio trash` resolves the owner's Trash from.
        let mut env = self.inner.env.clone();
        env.insert("HOME".to_string(), self.inner.owner_home.to_string_lossy().into_owned());
        crate::trash::trash_path(&self.dir(), &env)?;
        *self.inner.log_cache.lock().unwrap() = LogCache::default();
        self.inner.logger.info("trashed the conversation", json!({}));
        self.announce();
        Ok(())
    }

    // ── Shutdown ──────────────────────────────────────────────────────

    /// Refuse new turns, abort the running one, and end the event streams.
    pub fn shut_down(&self) {
        let (abort, closers) = {
            let mut state = self.inner.state.lock().unwrap();
            state.shutting_down = true;
            let closers: Vec<_> = state.listeners.drain(..).map(|listener| listener.close).collect();
            (state.admission.clone(), closers)
        };
        self.inner.wake.notify_all();
        // The ghost says nothing more of how it stands: its file goes with it.
        {
            let _file = self.inner.state_file.lock().unwrap();
            if let Some(path) = self.state_path() {
                let _ = std::fs::remove_file(path);
            }
        }
        if let Some(abort) = abort {
            abort.abort();
        }
        if let Some(answerer) = &self.inner.answerer {
            answerer.shut_down();
        }
        for close in closers {
            close();
        }
    }
}

impl TurnAdmission {
    /// Run the turn on this thread: every event but the last through `emit`,
    /// then exactly one terminal `done` or `error`.
    pub fn run(mut self, emit: Emit) {
        let outcome = self.host.run_admitted(&self.prompt, self.command.as_ref(), &emit, &self.abort);
        // A turn that failed outside its passes (its log could not be written) is still a turn that ended.
        let terminal = outcome.unwrap_or_else(|error| error_event(if self.abort.is_aborted() { "aborted" } else { "error" }, &error.message));
        emit(terminal.clone());
        {
            let mut state = self.host.inner.state.lock().unwrap();
            state.admission = None;
            state.live = None;
            state.doing = None;
            self.active = false;
        }
        let host = self.host.clone();
        let abort = self.abort.clone();
        host.announce();
        // An alert observes a settled turn; a slow push service never holds the conversation busy.
        std::thread::spawn(move || {
            host.alert(&terminal, &abort);
        });
    }
}

#[cfg(test)]
#[path = "fake_answerer.rs"]
pub(crate) mod fake_answerer;

#[cfg(test)]
#[path = "conversation_host_tests.rs"]
mod tests;
