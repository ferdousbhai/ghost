//! Multi-runtime conversational answerer:
//! routes each pass across the pure-Rust local three-tool agent
//! ([`LocalBackend`]: `omarchy-local-ai` or standalone `llama.cpp`) and
//! Omarchy's installed agent CLIs — `agy` ACP ([`AgyBackend`]), Claude Code
//! `stream-json` ([`ClaudeBackend`]), and Codex `app-server`
//! ([`CodexBackend`]) — walking a user-configurable priority order
//! (`modelOrder`, default `local → agy → claude → codex`) with Omarchy token
//! quota awareness and live rate-limit failover, while decision classification
//! always runs directly in Rust via [`DecisionClient`].
use crate::abort::Abort;
use crate::agy_turn::{AgyBackend, find_agent, has_session_for as has_agy_session, list_agent_models};
use crate::claude_turn::{ClaudeBackend, find_claude, has_session_for as has_claude_session, list_claude_models};
use crate::codex_turn::{CodexBackend, find_codex, has_session_for as has_codex_session, list_codex_models};
use crate::decision::{DecisionRequest, DecisionResponse};
use crate::decision_client::DecisionClient;
use crate::env::Env;
use crate::local_turn::{LocalBackend, LocalChoice};
use crate::quota::{DEFAULT_ORDER, QuotaTracker, RuntimeKind, RuntimeSummary, looks_like_quota_error, signed_out_runtime};
use crate::turn::{
    Answerer, Answering, NO_MODEL, PassEvent, PassInput, RoutePreference, RuntimeSnapshot, conversation_messages_raw, handoff_context,
    handoff_context_from_entries,
};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const HANDOFF_MAX_CHARS: usize = 16_000;

/// One conversational model returned by `ghost model list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    pub name: String,
    pub cloud: bool,
    pub runtime: &'static str,
    pub context: Option<u64>,
}

/// Parsed routing target for `"model"` in `config.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelTarget<'a> {
    /// Automatic default (`None` / `"default"`): walk `modelOrder` skipping unavailable/exhausted runtimes.
    Default,
    /// Strictly local auto (`"local"`).
    LocalAuto,
    /// Strictly one Omarchy local/paired recipe (`"local/<recipe>"`).
    LocalOmarchy(&'a str),
    /// Strictly one LiteRT-LM OpenAI model (`"litert-lm/<id>"`).
    LocalLiteRt(&'a str),
    /// Strictly one standalone `llama.cpp` chat model (`"llama.cpp/<id>"`).
    LocalLlama(&'a str),
    /// `agy`'s default model (`"agy"`).
    AgyDefault,
    /// One pinned `agy` model id (`"agy/<id>"` or `"<agy-id>"`).
    AgyModel(&'a str),
    /// Claude Code's default model (`"claude"`).
    ClaudeDefault,
    /// One pinned Claude Code model (`"claude/<id>"`).
    ClaudeModel(&'a str),
    /// Codex CLI's default model (`"codex"`).
    CodexDefault,
    /// One pinned Codex CLI model (`"codex/<id>"`).
    CodexModel(&'a str),
}

fn classify(chosen: Option<&str>) -> ModelTarget<'_> {
    match chosen {
        None => ModelTarget::Default,
        Some("local") => ModelTarget::LocalAuto,
        Some("agy") => ModelTarget::AgyDefault,
        Some("claude") => ModelTarget::ClaudeDefault,
        Some("codex") => ModelTarget::CodexDefault,
        Some(raw) => {
            if let Some(recipe) = raw.strip_prefix("local/") {
                ModelTarget::LocalOmarchy(recipe)
            } else if let Some(id) = raw.strip_prefix("litert-lm/") {
                ModelTarget::LocalLiteRt(id)
            } else if let Some(id) = raw.strip_prefix("llama.cpp/") {
                ModelTarget::LocalLlama(id)
            } else if let Some(id) = raw.strip_prefix("agy/") {
                ModelTarget::AgyModel(id)
            } else if let Some(id) = raw.strip_prefix("claude/") {
                ModelTarget::ClaudeModel(id)
            } else if let Some(id) = raw.strip_prefix("codex/") {
                ModelTarget::CodexModel(id)
            } else {
                ModelTarget::AgyModel(raw)
            }
        }
    }
}

/// List all available conversational models on this machine across installed runtimes:
/// local (`omarchy-local-ai`, standalone `llama.cpp`), `agy`, `claude`, and `codex`.
pub fn list_all_models(env: &Env, home: &Path, search: &[String]) -> Result<Vec<ListedModel>, String> {
    let local_models: Vec<ListedModel> = LocalBackend::new(env.clone(), home.to_path_buf())
        .list_models()
        .into_iter()
        .map(|m| ListedModel { id: m.id, name: m.name, cloud: false, runtime: "local", context: m.context })
        .collect();

    let (agy_res, claude_res, codex_res) = std::thread::scope(|s| {
        let agy_h = s.spawn(|| find_agent(env).map(|_| list_agent_models(env, &[])));
        let claude_h = s.spawn(|| find_claude(env).map(|_| list_claude_models(env)));
        let codex_h = s.spawn(|| find_codex(env).map(|_| list_codex_models(env)));
        (agy_h.join().unwrap_or(None), claude_h.join().unwrap_or(None), codex_h.join().unwrap_or(None))
    });

    let mut combined = local_models;
    let mut first_err: Option<String> = None;

    if let Some(res) = agy_res {
        match res {
            Ok(list) => {
                for m in list {
                    combined.push(ListedModel { id: m.id, name: m.name, cloud: true, runtime: "agy", context: None });
                }
            }
            Err(err) => {
                first_err.get_or_insert(err);
            }
        }
    }
    if let Some(res) = claude_res {
        match res {
            Ok(list) => {
                for m in list {
                    combined.push(ListedModel { id: m.id, name: m.name, cloud: true, runtime: "claude", context: None });
                }
            }
            Err(err) => {
                first_err.get_or_insert(err);
            }
        }
    }
    if let Some(res) = codex_res {
        match res {
            Ok(list) => {
                for m in list {
                    combined.push(ListedModel { id: m.id, name: m.name, cloud: true, runtime: "codex", context: None });
                }
            }
            Err(err) => {
                first_err.get_or_insert(err);
            }
        }
    }

    if combined.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }

    if search.is_empty() {
        return Ok(combined);
    }
    Ok(combined
        .into_iter()
        .filter(|m| {
            let where_word = if m.cloud { "cloud" } else { "local" };
            let hay = format!("{} {} {} {where_word}", m.id, m.name, m.runtime).to_ascii_lowercase();
            search.iter().all(|term| hay.contains(&term.to_ascii_lowercase()))
        })
        .collect())
}

/// Whether this machine has any local model or installed agent CLI (`agy`, `claude`, `codex`).
pub fn has_any_model(env: &Env, home: &Path) -> bool {
    if find_agent(env).is_some() || find_claude(env).is_some() || find_codex(env).is_some() {
        return true;
    }
    LocalBackend::new(env.clone(), home.to_path_buf()).answering(LocalChoice::Auto, None).is_some()
}

/// Composes the local three-tool backend, `agy` ACP, Claude Code `stream-json`,
/// Codex `app-server`, Omarchy quota tracking, and the pure-Rust decision engine.
pub struct GhostAnswerer {
    env: Env,
    named: Mutex<Option<String>>,
    order: Mutex<Vec<RuntimeKind>>,
    local: LocalBackend,
    agy: AgyBackend,
    claude: ClaudeBackend,
    codex: CodexBackend,
    decisions: Arc<DecisionClient>,
    quota: QuotaTracker,
    active_local_turns: AtomicUsize,
}

struct ActiveGuard<'a>(&'a AtomicUsize);

impl<'a> ActiveGuard<'a> {
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl GhostAnswerer {
    pub fn new(env: Env, owner_home: PathBuf, model: Option<String>, model_order: Option<Vec<RuntimeKind>>, decision_model: Option<String>) -> Self {
        let decisions = Arc::new(DecisionClient::new(env.clone(), owner_home.clone(), decision_model));
        let local = LocalBackend::new(env.clone(), owner_home.clone()).with_decisions(Arc::clone(&decisions));
        let agy = AgyBackend::new(env.clone(), owner_home.clone());
        let claude = ClaudeBackend::new(env.clone(), owner_home.clone());
        let codex = CodexBackend::new(env.clone());
        let quota = QuotaTracker::new(env.clone(), owner_home);
        let order = model_order.filter(|o| !o.is_empty()).unwrap_or_else(|| DEFAULT_ORDER.to_vec());
        Self {
            env,
            named: Mutex::new(model),
            order: Mutex::new(order),
            local,
            agy,
            claude,
            codex,
            decisions,
            quota,
            active_local_turns: AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_local(mut self, local: LocalBackend) -> Self {
        self.local = local;
        self
    }

    fn runtime_available(&self, rt: RuntimeKind) -> bool {
        match rt {
            RuntimeKind::Local => self.local.answering(LocalChoice::Auto, None).is_some(),
            RuntimeKind::Agy => find_agent(&self.env).is_some(),
            RuntimeKind::Claude => find_claude(&self.env).is_some(),
            RuntimeKind::Codex => find_codex(&self.env).is_some(),
        }
    }

    /// Ordered candidate runtimes for automatic default mode: installed, signed-in, non-exhausted
    /// runtimes first (in `modelOrder`), falling back to installed exhausted or signed-out runtimes only
    /// if every installed runtime appears so (so stale cache files never hard-lock).
    fn default_candidates(&self) -> Vec<RuntimeKind> {
        let order = self.order.lock().unwrap().clone();
        let mut ready = Vec::new();
        let mut held = Vec::new();
        for rt in order {
            if !self.runtime_available(rt) {
                continue;
            }
            let quota = if rt.is_cloud() { self.quota.status(rt) } else { Default::default() };
            if quota.exhausted || quota.signed_out {
                held.push(rt);
            } else {
                ready.push(rt);
            }
        }
        if !ready.is_empty() { ready } else { held }
    }

    fn has_cli_session(rt: RuntimeKind, cwd: &Path, lane: &str) -> bool {
        match rt {
            RuntimeKind::Local => true,
            RuntimeKind::Agy => has_agy_session(cwd, lane),
            RuntimeKind::Claude => has_claude_session(cwd, lane),
            RuntimeKind::Codex => has_codex_session(cwd, lane),
        }
    }

    /// On a CLI runtime's first pass in an existing lane, prepend a bounded `<prior-conversation>`
    /// handoff slice scoped to that lane so context carries across switches/failovers without leaking across lanes.
    fn cli_prompt<'a>(&self, rt: RuntimeKind, input: &'a PassInput) -> Cow<'a, str> {
        if Self::has_cli_session(rt, &input.cwd, &input.lane) {
            return Cow::Borrowed(&input.prompt);
        }
        let ctx = match &input.log {
            Some(entries) => handoff_context_from_entries(entries.as_ref(), &input.lane, HANDOFF_MAX_CHARS),
            None => handoff_context(&input.cwd, &input.lane, HANDOFF_MAX_CHARS),
        };
        match ctx {
            Some(ctx) => Cow::Owned(format!("{ctx}\n\n{}", input.prompt)),
            None => Cow::Borrowed(&input.prompt),
        }
    }

    fn run_local_with_history(&self, choice: LocalChoice<'_>, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let _active = ActiveGuard::enter(&self.active_local_turns);
        if !input.history.is_empty() {
            return self.local.turn(choice, input, on_event);
        }
        // If failover jumped from a CLI runtime to Local, replay this lane's entries up to its last assistant reply.
        let lane = &input.lane;
        let primary = crate::lanes::is_primary(lane);
        let build_raw = |entries: &[&crate::conversation_log::LogEntry]| -> Option<Vec<serde_json::Value>> {
            let last_assistant =
                entries.iter().rposition(|e| matches!(e, crate::conversation_log::LogEntry::Assistant { .. }) && e.lane_id() == lane)?;
            let filtered: Vec<&crate::conversation_log::LogEntry> = entries[..=last_assistant]
                .iter()
                .copied()
                .filter(|e| e.lane_id() == lane && (primary || !matches!(e, crate::conversation_log::LogEntry::Command { .. })))
                .collect();
            Some(conversation_messages_raw(&filtered))
        };
        let reloaded = if let Some(cached) = &input.log {
            let refs: Vec<&crate::conversation_log::LogEntry> = cached.iter().map(std::sync::Arc::as_ref).collect();
            build_raw(&refs).unwrap_or_default()
        } else {
            crate::conversation_log::read_log(&input.cwd)
                .ok()
                .flatten()
                .and_then(|entries| {
                    let refs: Vec<&crate::conversation_log::LogEntry> = entries.iter().collect();
                    build_raw(&refs)
                })
                .unwrap_or_default()
        };
        if reloaded.is_empty() {
            return self.local.turn(choice, input, on_event);
        }
        let with_history = PassInput {
            prompt: input.prompt.clone(),
            lane: input.lane.clone(),
            route: input.route,
            history: reloaded,
            log: input.log.clone(),
            persona: input.persona.clone(),
            cwd: input.cwd.clone(),
            env: input.env.clone(),
            steer: input.steer.clone(),
            abort: input.abort.clone(),
            elicit: input.elicit.clone(),
        };
        self.local.turn(choice, &with_history, on_event)
    }

    fn run_runtime(&self, rt: RuntimeKind, model_id: Option<&str>, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        match rt {
            RuntimeKind::Local => self.run_local_with_history(LocalChoice::Auto, input, on_event),
            RuntimeKind::Agy => {
                let prompt = self.cli_prompt(rt, input);
                self.agy.turn_with_prompt(model_id, &prompt, input, on_event)
            }
            RuntimeKind::Claude => {
                let prompt = self.cli_prompt(rt, input);
                self.claude.turn(model_id, &prompt, input, on_event)
            }
            RuntimeKind::Codex => {
                let prompt = self.cli_prompt(rt, input);
                self.codex.turn(model_id, &prompt, input, on_event)
            }
        }
    }

    fn answering_for_runtime(&self, rt: RuntimeKind, model_id: Option<&str>, chosen: Option<String>) -> Option<Answering> {
        let quota_tier = rt.is_cloud().then(|| self.quota.status(rt).tier).flatten();
        match rt {
            RuntimeKind::Local => self.local.answering(LocalChoice::Auto, chosen),
            RuntimeKind::Agy => self.agy.answering(model_id, chosen, quota_tier),
            RuntimeKind::Claude => self.claude.answering(model_id, chosen, quota_tier),
            RuntimeKind::Codex => self.codex.answering(model_id, chosen, quota_tier),
        }
    }
}

impl Answerer for GhostAnswerer {
    fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let chosen = self.named.lock().unwrap().clone();
        match classify(chosen.as_deref()) {
            ModelTarget::Default => {
                let mut candidates = self.default_candidates();
                if candidates.is_empty() {
                    return Err(NO_MODEL.to_string());
                }
                match input.route {
                    RoutePreference::Local => {
                        // Confidential/private data query: strictly stay local (fail closed rather than
                        // sending a privacy-routed turn to a cloud runtime).
                        candidates.retain(|r| *r == RuntimeKind::Local);
                        if candidates.is_empty() {
                            return Err("This turn was routed to a local model for privacy, but no local model is ready (`ghost model` can choose a cloud model explicitly).".to_string());
                        }
                    }
                    RoutePreference::Cloud => {
                        // Coding, complex reasoning, or general knowledge: prefer cloud runtimes in
                        // `modelOrder` priority (respecting quota), falling back to `local` if none is ready.
                        candidates.sort_by_key(|r| u8::from(!r.is_cloud()));
                    }
                    RoutePreference::Auto => {
                        // If another parallel lane is already running on `local`, overflow this unclassified
                        // lane to the next available runtime in `modelOrder` so asides stay responsive.
                        if candidates.first() == Some(&RuntimeKind::Local)
                            && candidates.len() > 1
                            && self.active_local_turns.load(Ordering::SeqCst) > 0
                        {
                            candidates.rotate_left(1);
                        }
                    }
                }
                for (idx, rt) in candidates.iter().copied().enumerate() {
                    let mut saw_output = false;
                    let mut wrapped = |ev: PassEvent| {
                        if matches!(ev, PassEvent::Text { .. } | PassEvent::ToolStart { .. } | PassEvent::Taken(_)) {
                            saw_output = true;
                        }
                        on_event(ev);
                    };
                    match self.run_runtime(rt, None, input, &mut wrapped) {
                        Ok(()) => return Ok(()),
                        Err(err) => {
                            let why = if !rt.is_cloud() {
                                None
                            } else if looks_like_quota_error(&err) {
                                self.quota.record_exhausted(rt, None);
                                Some("quota reached")
                            } else if signed_out_runtime(&err) == Some(rt) {
                                self.quota.record_signed_out(rt);
                                Some("is not signed in")
                            } else {
                                None
                            };
                            if let Some(why) = why
                                && !saw_output
                                && !input.abort.is_aborted()
                                && let Some(&next) = candidates.get(idx + 1)
                            {
                                on_event(PassEvent::Thinking {
                                    block: "load".to_string(),
                                    delta: format!("{} {why}; switching to {}…", rt.display_name(), next.display_name()),
                                });
                                continue;
                            }
                            return Err(err);
                        }
                    }
                }
                Err(NO_MODEL.to_string())
            }
            ModelTarget::LocalAuto => self.run_local_with_history(LocalChoice::Auto, input, on_event),
            ModelTarget::LocalOmarchy(recipe) => self.run_local_with_history(LocalChoice::Omarchy(recipe), input, on_event),
            ModelTarget::LocalLiteRt(id) => self.run_local_with_history(LocalChoice::LiteRt(id), input, on_event),
            ModelTarget::LocalLlama(id) => self.run_local_with_history(LocalChoice::Llama(id), input, on_event),
            ModelTarget::AgyDefault => {
                if find_agent(&self.env).is_none() {
                    return Err("`agy` is not installed on this machine (`ghost model default` or `ghost model local` switches to another runtime)."
                        .to_string());
                }
                let res = self.run_runtime(RuntimeKind::Agy, None, input, on_event);
                if let Err(ref err) = res
                    && looks_like_quota_error(err)
                {
                    self.quota.record_exhausted(RuntimeKind::Agy, None);
                }
                res
            }
            ModelTarget::AgyModel(id) => {
                if find_agent(&self.env).is_none() {
                    return Err(format!(
                        "`agy` is not installed on this machine, so \"{id}\" cannot answer (`ghost model default` switches to another runtime)."
                    ));
                }
                let res = self.run_runtime(RuntimeKind::Agy, Some(id), input, on_event);
                if let Err(ref err) = res
                    && looks_like_quota_error(err)
                {
                    self.quota.record_exhausted(RuntimeKind::Agy, None);
                }
                res
            }
            ModelTarget::ClaudeDefault => {
                if find_claude(&self.env).is_none() {
                    return Err("`claude` is not installed on this machine (`ghost model default` switches to another runtime).".to_string());
                }
                let res = self.run_runtime(RuntimeKind::Claude, None, input, on_event);
                if let Err(ref err) = res
                    && looks_like_quota_error(err)
                {
                    self.quota.record_exhausted(RuntimeKind::Claude, None);
                }
                res
            }
            ModelTarget::ClaudeModel(id) => {
                if find_claude(&self.env).is_none() {
                    return Err(format!(
                        "`claude` is not installed on this machine, so \"claude/{id}\" cannot answer (`ghost model default` switches to another runtime)."
                    ));
                }
                let res = self.run_runtime(RuntimeKind::Claude, Some(id), input, on_event);
                if let Err(ref err) = res
                    && looks_like_quota_error(err)
                {
                    self.quota.record_exhausted(RuntimeKind::Claude, None);
                }
                res
            }
            ModelTarget::CodexDefault => {
                if find_codex(&self.env).is_none() {
                    return Err("`codex` is not installed on this machine (`ghost model default` switches to another runtime).".to_string());
                }
                let res = self.run_runtime(RuntimeKind::Codex, None, input, on_event);
                if let Err(ref err) = res
                    && looks_like_quota_error(err)
                {
                    self.quota.record_exhausted(RuntimeKind::Codex, None);
                }
                res
            }
            ModelTarget::CodexModel(id) => {
                if find_codex(&self.env).is_none() {
                    return Err(format!(
                        "`codex` is not installed on this machine, so \"codex/{id}\" cannot answer (`ghost model default` switches to another runtime)."
                    ));
                }
                let res = self.run_runtime(RuntimeKind::Codex, Some(id), input, on_event);
                if let Err(ref err) = res
                    && looks_like_quota_error(err)
                {
                    self.quota.record_exhausted(RuntimeKind::Codex, None);
                }
                res
            }
        }
    }

    fn set_idle_sink(&self, sink: crate::turn::IdleSink) {
        self.agy.set_idle_sink(sink.clone());
        self.claude.set_idle_sink(sink.clone());
        self.codex.set_idle_sink(sink);
    }

    fn answering(&self) -> Option<Answering> {
        let chosen = self.named.lock().unwrap().clone();
        match classify(chosen.as_deref()) {
            ModelTarget::Default => {
                let first = self.default_candidates().into_iter().next()?;
                self.answering_for_runtime(first, None, None)
            }
            ModelTarget::LocalAuto => self.local.answering(LocalChoice::Auto, chosen),
            ModelTarget::LocalOmarchy(recipe) => self.local.answering(LocalChoice::Omarchy(recipe), chosen.clone()),
            ModelTarget::LocalLiteRt(id) => self.local.answering(LocalChoice::LiteRt(id), chosen.clone()),
            ModelTarget::LocalLlama(id) => self.local.answering(LocalChoice::Llama(id), chosen.clone()),
            ModelTarget::AgyDefault => self.answering_for_runtime(RuntimeKind::Agy, None, chosen),
            ModelTarget::AgyModel(id) => self.answering_for_runtime(RuntimeKind::Agy, Some(id), chosen.clone()),
            ModelTarget::ClaudeDefault => self.answering_for_runtime(RuntimeKind::Claude, None, chosen),
            ModelTarget::ClaudeModel(id) => self.answering_for_runtime(RuntimeKind::Claude, Some(id), chosen.clone()),
            ModelTarget::CodexDefault => self.answering_for_runtime(RuntimeKind::Codex, None, chosen),
            ModelTarget::CodexModel(id) => self.answering_for_runtime(RuntimeKind::Codex, Some(id), chosen.clone()),
        }
    }

    fn needs_history(&self) -> bool {
        let chosen = self.named.lock().unwrap().clone();
        match classify(chosen.as_deref()) {
            ModelTarget::Default => self.default_candidates().first() == Some(&RuntimeKind::Local),
            ModelTarget::LocalAuto | ModelTarget::LocalOmarchy(_) | ModelTarget::LocalLiteRt(_) | ModelTarget::LocalLlama(_) => true,
            ModelTarget::AgyDefault
            | ModelTarget::AgyModel(_)
            | ModelTarget::ClaudeDefault
            | ModelTarget::ClaudeModel(_)
            | ModelTarget::CodexDefault
            | ModelTarget::CodexModel(_) => false,
        }
    }

    fn choose_model(&self, named: Option<String>) {
        *self.named.lock().unwrap() = named;
    }

    fn model_order(&self) -> Vec<RuntimeKind> {
        self.order.lock().unwrap().clone()
    }

    fn choose_model_order(&self, order: Option<Vec<RuntimeKind>>) {
        *self.order.lock().unwrap() = order.filter(|o| !o.is_empty()).unwrap_or_else(|| DEFAULT_ORDER.to_vec());
    }

    fn runtimes(&self) -> Vec<RuntimeSummary> {
        let order = self.order.lock().unwrap().clone();
        let chosen = self.named.lock().unwrap().clone();
        let mut summaries: Vec<RuntimeSummary> = order
            .into_iter()
            .map(|id| {
                let available = self.runtime_available(id);
                let quota = if id.is_cloud() { self.quota.status(id) } else { Default::default() };
                RuntimeSummary {
                    id,
                    available,
                    active: false,
                    exhausted: available && quota.exhausted,
                    signed_out: available && quota.signed_out,
                    remaining_percent: quota.remaining_percent,
                    resets_at: quota.resets_at,
                    tier: quota.tier,
                }
            })
            .collect();
        let active_rt = match classify(chosen.as_deref()) {
            ModelTarget::Default => summaries.iter().find(|s| s.ready()).or_else(|| summaries.iter().find(|s| s.available)).map(|s| s.id),
            ModelTarget::LocalAuto => summaries.iter().find(|s| s.id == RuntimeKind::Local && s.available).map(|s| s.id),
            ModelTarget::LocalOmarchy(recipe) => self.local.answering(LocalChoice::Omarchy(recipe), None).map(|_| RuntimeKind::Local),
            ModelTarget::LocalLiteRt(id) => self.local.answering(LocalChoice::LiteRt(id), None).map(|_| RuntimeKind::Local),
            ModelTarget::LocalLlama(id) => self.local.answering(LocalChoice::Llama(id), None).map(|_| RuntimeKind::Local),
            ModelTarget::AgyDefault | ModelTarget::AgyModel(_) => summaries.iter().find(|s| s.id == RuntimeKind::Agy && s.available).map(|s| s.id),
            ModelTarget::ClaudeDefault | ModelTarget::ClaudeModel(_) => {
                summaries.iter().find(|s| s.id == RuntimeKind::Claude && s.available).map(|s| s.id)
            }
            ModelTarget::CodexDefault | ModelTarget::CodexModel(_) => {
                summaries.iter().find(|s| s.id == RuntimeKind::Codex && s.available).map(|s| s.id)
            }
        };
        if let Some(active_rt) = active_rt
            && let Some(entry) = summaries.iter_mut().find(|s| s.id == active_rt)
        {
            entry.active = true;
        }
        summaries
    }

    fn warm_session(&self, cwd: &Path, persona: &str) {
        let chosen = self.named.lock().unwrap().clone();
        // Only warm `agy acp` if the active selection resolves to `agy`, avoiding idle subprocesses on other hosts.
        let agy_model = match classify(chosen.as_deref()) {
            ModelTarget::Default if self.default_candidates().first() == Some(&RuntimeKind::Agy) => Some(None),
            ModelTarget::AgyDefault => Some(None),
            ModelTarget::AgyModel(id) => Some(Some(id)),
            _ => None,
        };
        if let Some(model_id) = agy_model {
            self.agy.warm_session(cwd, persona, model_id);
        }
    }

    fn reset_session(&self) {
        self.agy.reset_session();
        self.claude.reset_session();
        self.codex.reset_session();
    }

    fn shut_down(&self) {
        self.agy.shut_down();
        self.claude.shut_down();
        self.codex.shut_down();
    }

    fn deciding(&self) -> Option<Answering> {
        self.decisions.deciding()
    }

    fn choose_decision(&self, named: Option<String>) {
        self.decisions.choose(named);
    }

    fn decide(&self, request: &DecisionRequest, abort: &Abort) -> Result<DecisionResponse, String> {
        self.decisions.decide(request, abort)
    }

    fn snapshot(&self) -> RuntimeSnapshot {
        let order = self.order.lock().unwrap().clone();
        let chosen = self.named.lock().unwrap().clone();
        let mut local_auto: Option<Option<Answering>> = None;
        let mut summaries: Vec<RuntimeSummary> = order
            .iter()
            .copied()
            .map(|id| {
                let available = match id {
                    RuntimeKind::Local => local_auto.get_or_insert_with(|| self.local.answering(LocalChoice::Auto, None)).is_some(),
                    RuntimeKind::Agy => find_agent(&self.env).is_some(),
                    RuntimeKind::Claude => find_claude(&self.env).is_some(),
                    RuntimeKind::Codex => find_codex(&self.env).is_some(),
                };
                let quota = if id.is_cloud() { self.quota.status(id) } else { Default::default() };
                RuntimeSummary {
                    id,
                    available,
                    active: false,
                    exhausted: available && quota.exhausted,
                    signed_out: available && quota.signed_out,
                    remaining_percent: quota.remaining_percent,
                    resets_at: quota.resets_at,
                    tier: quota.tier,
                }
            })
            .collect();
        let tier_of = |rt: RuntimeKind| summaries.iter().find(|s| s.id == rt).and_then(|s| s.tier.clone());
        let (active_rt, model) = match classify(chosen.as_deref()) {
            ModelTarget::Default => {
                let selected = summaries.iter().find(|s| s.ready()).or_else(|| summaries.iter().find(|s| s.available)).map(|s| s.id);
                let ans = selected.and_then(|rt| match rt {
                    RuntimeKind::Local => local_auto.take().flatten().or_else(|| self.local.answering(LocalChoice::Auto, None)),
                    RuntimeKind::Agy => self.agy.answering(None, None, tier_of(rt)),
                    RuntimeKind::Claude => self.claude.answering(None, None, tier_of(rt)),
                    RuntimeKind::Codex => self.codex.answering(None, None, tier_of(rt)),
                });
                (selected, ans)
            }
            ModelTarget::LocalAuto => {
                let ans = local_auto
                    .take()
                    .flatten()
                    .map(|mut a| {
                        a.chosen = chosen.clone();
                        a
                    })
                    .or_else(|| self.local.answering(LocalChoice::Auto, chosen.clone()));
                (ans.is_some().then_some(RuntimeKind::Local), ans)
            }
            ModelTarget::LocalOmarchy(recipe) => {
                let ans = self.local.answering(LocalChoice::Omarchy(recipe), chosen.clone());
                (ans.is_some().then_some(RuntimeKind::Local), ans)
            }
            ModelTarget::LocalLiteRt(id) => {
                let ans = self.local.answering(LocalChoice::LiteRt(id), chosen.clone());
                (ans.is_some().then_some(RuntimeKind::Local), ans)
            }
            ModelTarget::LocalLlama(id) => {
                let ans = self.local.answering(LocalChoice::Llama(id), chosen.clone());
                (ans.is_some().then_some(RuntimeKind::Local), ans)
            }
            ModelTarget::AgyDefault => {
                let avail = summaries.iter().any(|s| s.id == RuntimeKind::Agy && s.available);
                let ans = self.agy.answering(None, chosen.clone(), tier_of(RuntimeKind::Agy));
                (avail.then_some(RuntimeKind::Agy), ans)
            }
            ModelTarget::AgyModel(id) => {
                let avail = summaries.iter().any(|s| s.id == RuntimeKind::Agy && s.available);
                let ans = self.agy.answering(Some(id), chosen.clone(), tier_of(RuntimeKind::Agy));
                (avail.then_some(RuntimeKind::Agy), ans)
            }
            ModelTarget::ClaudeDefault => {
                let avail = summaries.iter().any(|s| s.id == RuntimeKind::Claude && s.available);
                let ans = self.claude.answering(None, chosen.clone(), tier_of(RuntimeKind::Claude));
                (avail.then_some(RuntimeKind::Claude), ans)
            }
            ModelTarget::ClaudeModel(id) => {
                let avail = summaries.iter().any(|s| s.id == RuntimeKind::Claude && s.available);
                let ans = self.claude.answering(Some(id), chosen.clone(), tier_of(RuntimeKind::Claude));
                (avail.then_some(RuntimeKind::Claude), ans)
            }
            ModelTarget::CodexDefault => {
                let avail = summaries.iter().any(|s| s.id == RuntimeKind::Codex && s.available);
                let ans = self.codex.answering(None, chosen.clone(), tier_of(RuntimeKind::Codex));
                (avail.then_some(RuntimeKind::Codex), ans)
            }
            ModelTarget::CodexModel(id) => {
                let avail = summaries.iter().any(|s| s.id == RuntimeKind::Codex && s.available);
                let ans = self.codex.answering(Some(id), chosen.clone(), tier_of(RuntimeKind::Codex));
                (avail.then_some(RuntimeKind::Codex), ans)
            }
        };
        if let Some(active_rt) = active_rt
            && let Some(entry) = summaries.iter_mut().find(|s| s.id == active_rt)
        {
            entry.active = true;
        }
        let deciding = self.decisions.deciding();
        RuntimeSnapshot { model, model_order: order, runtimes: summaries, deciding }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Server;
    use crate::omarchy_engine::tests::{Scratch as EngineScratch, model as engine_model};
    use crate::turn::{ElicitationReply, PassEvent};
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    fn write_exec(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn default_prefers_local_over_agy_and_falls_back_to_agy_when_no_local_exists() {
        let local_server = Server::start("127.0.0.1:0".parse().unwrap(), |_req, responder| {
            let mut stream = responder.event_stream().unwrap();
            stream.write("data: {\"choices\":[{\"delta\":{\"content\":\"from-local\"}}]}\n\ndata: [DONE]\n\n").unwrap();
        })
        .unwrap();

        let scratch = EngineScratch::new(Some(json!({
            "models": { "qwen": engine_model("qwen", "active", local_server.address.port()) },
            "last": "qwen"
        })));
        let fake_agy = scratch.0.join("fake-agy");
        write_exec(&fake_agy, "#!/bin/sh\nif [ \"$1\" = models ]; then printf 'gemini-4\\tGemini 4\\n'; exit 0; fi\nexit 1\n");

        let env = Env::from([
            ("GHOST_AGENT".into(), fake_agy.to_string_lossy().into_owned()),
            ("GHOST_CLAUDE".into(), scratch.0.join("missing-claude").to_string_lossy().into_owned()),
            ("GHOST_CODEX".into(), scratch.0.join("missing-codex").to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LITERT_LM_BASE_URL".into(), "none".into()),
            ("XDG_STATE_HOME".into(), scratch.0.join("state").to_string_lossy().into_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]);
        let local = LocalBackend::new(env.clone(), scratch.0.clone()).with_engine(scratch.engine(0));
        let answerer = GhostAnswerer::new(env.clone(), scratch.0.clone(), None, None, None).with_local(local);

        let ans = answerer.answering().unwrap();
        assert!(!ans.cloud);
        assert_eq!(ans.runtime.as_deref(), Some("local"));
        assert_eq!(ans.name.as_deref(), Some("QWEN"));
        assert_eq!(ans.chosen, None);
        assert!(answerer.needs_history());

        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let input = PassInput {
            prompt: "Hello".into(),
            lane: "main".into(),
            route: RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: "Brief.".into(),
            cwd: conv,
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        let mut said = String::new();
        answerer
            .turn(&input, &mut |ev| {
                if let PassEvent::Text { delta, .. } = ev {
                    said.push_str(&delta);
                }
            })
            .unwrap();
        assert_eq!(said, "from-local");

        answerer.choose_model(Some("agy".into()));
        let agy_ans = answerer.answering().unwrap();
        assert!(agy_ans.cloud);
        assert_eq!(agy_ans.runtime.as_deref(), Some("agy"));
        assert_eq!(agy_ans.chosen.as_deref(), Some("agy"));
        assert!(!answerer.needs_history());

        std::fs::remove_file(scratch.0.join(".local/state/omarchy/agent-local/status.json")).unwrap();
        answerer.choose_model(Some("local".into()));
        assert_eq!(answerer.answering(), None);
        let err = answerer.turn(&input, &mut |_| {}).unwrap_err();
        assert!(err.contains("No local model is ready"), "{err}");

        answerer.choose_model(None);
        let fallback = answerer.answering().unwrap();
        assert!(fallback.cloud);
        assert_eq!(fallback.runtime.as_deref(), Some("agy"));
        assert_eq!(fallback.chosen, None);
        assert!(!answerer.needs_history());

        local_server.close();
    }

    #[test]
    fn quota_order_skips_exhausted_agy_and_fails_over_live_from_claude_to_codex_with_handoff() {
        let scratch = EngineScratch::new(None);
        let usage_dir = scratch.0.join("state/omarchy/agents/usage");
        std::fs::create_dir_all(&usage_dir).unwrap();
        // Mark `agy` 100% exhausted in Omarchy usage state (reset far in future).
        std::fs::write(
            usage_dir.join("agy.json"),
            json!({
                "schemaVersion": 1,
                "tierLabel": "Google AI Ultra",
                "limits": [{ "label": "Session (5-hour)", "percent": 1.0, "resetsAt": "2099-01-01T00:00:00Z" }]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            usage_dir.join("claude.json"),
            json!({
                "schemaVersion": 1,
                "tierLabel": "Max 20x",
                "limits": [{ "label": "Weekly (7-day)", "percent": 0.9, "resetsAt": "2099-01-01T00:00:00Z" }]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            usage_dir.join("codex.json"),
            json!({
                "schemaVersion": 1,
                "tierLabel": "Plus",
                "limits": [{ "label": "720h window", "percent": 0.1, "resetsAt": "2099-01-01T00:00:00Z" }]
            })
            .to_string(),
        )
        .unwrap();

        let fake_agy = scratch.0.join("fake-agy");
        write_exec(&fake_agy, "#!/bin/sh\nexit 1\n");

        // Claude responds to initialize, then rejects with a live rate-limit error.
        let fake_claude = scratch.0.join("fake-claude");
        write_exec(
            &fake_claude,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("type") == "control_request":
        print(json.dumps({"type":"control_response","response":{"subtype":"success","request_id":msg["request_id"],"response":{"models":[],"account":{"subscriptionType":"Max 20x"}}}}), flush=True)
    elif msg.get("type") == "user":
        print(json.dumps({"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}), flush=True)
        print(json.dumps({"type":"result","subtype":"error_during_execution","is_error":True,"result":"You've hit your limit"}), flush=True)
"#,
        );

        // Codex echoes back the prompt it received so we can verify cross-runtime handoff!
        let fake_codex = scratch.0.join("fake-codex");
        write_exec(
            &fake_codex,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"id": rid, "result": {}}), flush=True)
    elif m == "model/list":
        print(json.dumps({"id": rid, "result": {"data": [{"id": "gpt-6.4", "displayName": "GPT-6.4", "isDefault": True}]}}), flush=True)
    elif m == "thread/start":
        print(json.dumps({"id": rid, "result": {"thread": {"id": "t-codex"}}}), flush=True)
    elif m == "turn/start":
        print(json.dumps({"id": rid, "result": {"turn": {"id": "turn-1"}}}), flush=True)
        txt = msg["params"]["input"][-1]["text"]
        print(json.dumps({"method": "item/agentMessage/delta", "params": {"itemId": "m1", "delta": "CODEX:" + txt}}), flush=True)
        print(json.dumps({"method": "turn/completed", "params": {"turn": {"id": "turn-1", "status": "completed"}}}), flush=True)
"#,
        );

        let env = Env::from([
            ("GHOST_AGENT".into(), fake_agy.to_string_lossy().into_owned()),
            ("GHOST_CLAUDE".into(), fake_claude.to_string_lossy().into_owned()),
            ("GHOST_CODEX".into(), fake_codex.to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LITERT_LM_BASE_URL".into(), "none".into()),
            ("XDG_STATE_HOME".into(), scratch.0.join("state").to_string_lossy().into_owned()),
            ("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
        ]);

        let local = LocalBackend::new(env.clone(), scratch.0.clone()).with_engine(scratch.engine(0));
        let answerer = GhostAnswerer::new(env.clone(), scratch.0.clone(), None, None, None).with_local(local);

        // `agy` is exhausted, so automatic default immediately picks `claude`.
        let before = answerer.answering().unwrap();
        assert_eq!(before.runtime.as_deref(), Some("claude"));
        assert_eq!(before.tier.as_deref(), Some("Max 20x"));

        // Seed an existing conversation turn so Codex receives `<prior-conversation>` handoff.
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        crate::conversation_log::append_log(
            &conv,
            &[
                crate::conversation_log::new_conversation_entry(1),
                crate::conversation_log::LogEntry::user("Remember blue ferry", None),
                crate::conversation_log::LogEntry::Assistant {
                    at: "2026-12-12T00:00:00Z".into(),
                    content: vec![crate::conversation_log::AssistantPart::text("Noted blue ferry.")],
                    error: None,
                    lane: None,
                },
                crate::conversation_log::LogEntry::user("What color?", None),
            ],
        )
        .unwrap();

        let input = PassInput {
            prompt: "What color?".into(),
            lane: "main".into(),
            route: RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: "Brief.".into(),
            cwd: conv,
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        let mut said = String::new();
        let mut notices = Vec::new();
        answerer
            .turn(&input, &mut |ev| match ev {
                PassEvent::Text { delta, .. } => said.push_str(&delta),
                PassEvent::Thinking { block, delta } if block == "load" => notices.push(delta),
                _ => {}
            })
            .unwrap();

        assert!(notices.iter().any(|n| n.contains("Claude quota reached; switching to Codex")), "{notices:?}");
        assert!(said.starts_with("CODEX:"), "{said}");
        assert!(said.contains("<prior-conversation>"), "expected cross-runtime handoff: {said}");
        assert!(said.contains("Remember blue ferry"), "{said}");
        assert!(said.contains("What color?"), "{said}");

        // After live rate-limit rejection, Claude is marked exhausted in cooldown so Codex is now active!
        let after = answerer.answering().unwrap();
        assert_eq!(after.runtime.as_deref(), Some("codex"));
        let rts = answerer.runtimes();
        assert_eq!(rts.iter().map(|r| r.id).collect::<Vec<_>>(), DEFAULT_ORDER);
        assert!(rts.iter().find(|r| r.id == RuntimeKind::Agy).unwrap().exhausted);
        assert!(rts.iter().find(|r| r.id == RuntimeKind::Claude).unwrap().exhausted);
        assert!(rts.iter().find(|r| r.id == RuntimeKind::Codex).unwrap().active);

        // Changing runtime order puts Codex first explicitly.
        answerer.choose_model_order(Some(vec![RuntimeKind::Codex, RuntimeKind::Claude]));
        assert_eq!(answerer.model_order(), vec![RuntimeKind::Codex, RuntimeKind::Claude]);

        // A brand-new side lane "l2" gets its own isolated Codex session file and does NOT inherit main's `<prior-conversation>`.
        let input_l2 = PassInput { prompt: "Flight?".into(), lane: "l2".into(), ..input };
        let mut said_l2 = String::new();
        answerer
            .turn(&input_l2, &mut |ev| {
                if let PassEvent::Text { delta, .. } = ev {
                    said_l2.push_str(&delta);
                }
            })
            .unwrap();
        assert_eq!(said_l2, "CODEX:Flight?");
        assert!(has_codex_session(&input_l2.cwd, "l2"));
        assert!(!said_l2.contains("Remember blue ferry"));
        answerer.shut_down();
    }

    #[test]
    fn a_signed_out_runtime_is_passed_over_and_a_live_sign_in_refusal_fails_over() {
        let scratch = EngineScratch::new(None);
        let usage_dir = scratch.0.join("state/omarchy/agents/usage");
        std::fs::create_dir_all(&usage_dir).unwrap();
        // Omarchy found `agy`'s sign-in lapsed.
        std::fs::write(usage_dir.join("agy.json"), json!({ "schemaVersion": 1, "usageStatusText": "Sign-in expired", "limits": [] }).to_string())
            .unwrap();
        let fake_agy = scratch.0.join("fake-agy");
        write_exec(&fake_agy, "#!/bin/sh\nexit 1\n");
        // Claude answers its handshake, then refuses the turn as Claude Code does when its login is gone.
        let fake_claude = scratch.0.join("fake-claude");
        write_exec(
            &fake_claude,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("type") == "control_request":
        print(json.dumps({"type":"control_response","response":{"subtype":"success","request_id":msg["request_id"],"response":{"models":[]}}}), flush=True)
    elif msg.get("type") == "user":
        print(json.dumps({"type":"result","subtype":"error_during_execution","is_error":True,"result":"Not logged in \u00b7 Please run /login"}), flush=True)
"#,
        );
        let fake_codex = scratch.0.join("fake-codex");
        write_exec(
            &fake_codex,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"id": rid, "result": {}}), flush=True)
    elif m == "thread/start":
        print(json.dumps({"id": rid, "result": {"thread": {"id": "t-codex"}}}), flush=True)
    elif m == "turn/start":
        print(json.dumps({"id": rid, "result": {"turn": {"id": "turn-1"}}}), flush=True)
        print(json.dumps({"method": "item/agentMessage/delta", "params": {"itemId": "m1", "delta": "CODEX"}}), flush=True)
        print(json.dumps({"method": "turn/completed", "params": {"turn": {"id": "turn-1", "status": "completed"}}}), flush=True)
"#,
        );
        let env = Env::from([
            ("GHOST_AGENT".into(), fake_agy.to_string_lossy().into_owned()),
            ("GHOST_CLAUDE".into(), fake_claude.to_string_lossy().into_owned()),
            ("GHOST_CODEX".into(), fake_codex.to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LITERT_LM_BASE_URL".into(), "none".into()),
            ("XDG_STATE_HOME".into(), scratch.0.join("state").to_string_lossy().into_owned()),
            ("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
        ]);
        let local = LocalBackend::new(env.clone(), scratch.0.clone()).with_engine(scratch.engine(0));
        let answerer = GhostAnswerer::new(env.clone(), scratch.0.clone(), None, None, None).with_local(local);

        // `agy` is installed but signed out: Claude answers first, and `agy` says why it does not.
        assert_eq!(answerer.answering().unwrap().runtime.as_deref(), Some("claude"));
        let rts = answerer.runtimes();
        let agy = rts.iter().find(|r| r.id == RuntimeKind::Agy).unwrap();
        assert!(agy.available && agy.signed_out && !agy.ready() && !agy.active, "{agy:?}");
        assert_eq!(agy.to_json()["signedOut"], true);
        assert!(rts.iter().find(|r| r.id == RuntimeKind::Claude).unwrap().active);

        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let input = PassInput {
            prompt: "Hello?".into(),
            lane: "main".into(),
            route: RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: "Brief.".into(),
            cwd: conv,
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        let mut said = String::new();
        let mut notices = Vec::new();
        answerer
            .turn(&input, &mut |ev| match ev {
                PassEvent::Text { delta, .. } => said.push_str(&delta),
                PassEvent::Thinking { block, delta } if block == "load" => notices.push(delta),
                _ => {}
            })
            .unwrap();
        assert!(notices.iter().any(|n| n == "Claude is not signed in; switching to Codex…"), "{notices:?}");
        assert_eq!(said, "CODEX");

        // Pinned to Claude, the refusal is the turn's failure, and it names Omarchy's sign-in.
        answerer.choose_model(Some("claude".into()));
        let err = answerer.turn(&input, &mut |_| {}).unwrap_err();
        assert_eq!(err, "Claude is not signed in: run `omarchy agent account add claude`.");
        answerer.shut_down();
    }

    #[test]
    fn a_pass_that_took_a_steered_message_is_never_rerun_on_another_runtime_without_it() {
        let scratch = EngineScratch::new(None);
        let usage_dir = scratch.0.join("state/omarchy/agents/usage");
        std::fs::create_dir_all(&usage_dir).unwrap();
        for (agent, percent) in [("agy", 1.0), ("claude", 0.1), ("codex", 0.1)] {
            let limits = json!([{ "label": "Session (5-hour)", "percent": percent, "resetsAt": "2099-01-01T00:00:00Z" }]);
            std::fs::write(usage_dir.join(format!("{agent}.json")), json!({ "schemaVersion": 1, "limits": limits }).to_string()).unwrap();
        }
        // Claude takes the steered message, then hits its limit.
        let fake_claude = scratch.0.join("fake-claude");
        write_exec(
            &fake_claude,
            r#"#!/usr/bin/env python3
import json, sys
users = 0
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("type") == "control_request":
        print(json.dumps({"type":"control_response","response":{"subtype":"success","request_id":msg["request_id"],"response":{"models":[]}}}), flush=True)
    elif msg.get("type") == "user":
        users += 1
        print(json.dumps({"type":"user","message":msg["message"],"uuid":msg.get("uuid"),"isReplay":True}), flush=True)
        if users == 1:
            print(json.dumps({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}}), flush=True)
            print(json.dumps({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Hm."}}}), flush=True)
        if users == 2:
            print(json.dumps({"type":"result","subtype":"error_during_execution","is_error":True,"result":"You've hit your limit"}), flush=True)
"#,
        );
        let fake_codex = scratch.0.join("fake-codex");
        write_exec(&fake_codex, "#!/bin/sh\nexit 1\n");
        let env = Env::from([
            ("GHOST_AGENT".into(), scratch.0.join("no-agy").to_string_lossy().into_owned()),
            ("GHOST_CLAUDE".into(), fake_claude.to_string_lossy().into_owned()),
            ("GHOST_CODEX".into(), fake_codex.to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LITERT_LM_BASE_URL".into(), "none".into()),
            ("XDG_STATE_HOME".into(), scratch.0.join("state").to_string_lossy().into_owned()),
            ("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
        ]);
        let local = LocalBackend::new(env.clone(), scratch.0.clone()).with_engine(scratch.engine(0));
        let answerer = GhostAnswerer::new(env.clone(), scratch.0.clone(), None, None, None).with_local(local);
        assert_eq!(answerer.answering().unwrap().runtime.as_deref(), Some("claude"));
        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let input = PassInput {
            prompt: "Check the pier.".into(),
            lane: "main".into(),
            route: RoutePreference::Auto,
            history: Vec::new(),
            log: None,
            persona: "Brief.".into(),
            cwd: conv,
            env: env.clone(),
            steer: Default::default(),
            abort: Abort::new(),
            elicit: Arc::new(|_| ElicitationReply::Cancel),
        };
        // Steered in before it has said or done a thing.
        let steer = input.steer.clone();
        let mut events = Vec::new();
        let err = answerer
            .turn(&input, &mut |ev| {
                if events.is_empty() {
                    assert!(steer.offer("And the ferry?"));
                }
                events.push(ev)
            })
            .unwrap_err();
        assert!(looks_like_quota_error(&err), "{err}");
        assert_eq!(events.last(), Some(&PassEvent::Taken("And the ferry?".into())));
        assert_eq!(events.len(), 2);
        answerer.shut_down();
    }

    #[test]
    fn list_all_models_combines_local_agy_claude_and_codex_and_filters() {
        let llama = Server::start("127.0.0.1:0".parse().unwrap(), |_req, responder| {
            responder.json(200, &json!({ "data": [{ "id": "qwen3-8b", "name": "Qwen3 8B", "meta": { "n_ctx_train": 65536 } }] }));
        })
        .unwrap();
        let scratch = EngineScratch::new(Some(json!({
            "models": { "gemma4": engine_model("gemma4", "active", 11436) },
            "last": "gemma4"
        })));
        let fake_agy = scratch.0.join("fake-agy");
        write_exec(&fake_agy, "#!/bin/sh\nif [ \"$1\" = models ]; then printf 'gemini-4\\tGemini 4\\n'; exit 0; fi\nexit 1\n");
        let fake_claude = scratch.0.join("fake-claude");
        write_exec(
            &fake_claude,
            r#"#!/usr/bin/env python3
import json, sys
msg = json.loads(sys.stdin.readline())
print(json.dumps({"type":"control_response","response":{"subtype":"success","request_id":msg["request_id"],"response":{"models":[{"value":"opus","displayName":"Opus 5.5"}]}}}), flush=True)
"#,
        );
        let fake_codex = scratch.0.join("fake-codex");
        write_exec(
            &fake_codex,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") == "initialize":
        print(json.dumps({"id": msg["id"], "result": {}}), flush=True)
    elif msg.get("method") == "model/list":
        print(json.dumps({"id": msg["id"], "result": {"data": [{"id": "gpt-6.4", "displayName": "GPT-6.4"}]}}), flush=True)
        break
"#,
        );

        let env = Env::from([
            ("GHOST_AGENT".into(), fake_agy.to_string_lossy().into_owned()),
            ("GHOST_CLAUDE".into(), fake_claude.to_string_lossy().into_owned()),
            ("GHOST_CODEX".into(), fake_codex.to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), format!("http://{}", llama.address)),
            ("LITERT_LM_BASE_URL".into(), "none".into()),
            ("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
        ]);
        let all = list_all_models(&env, &scratch.0, &[]).unwrap();
        let ids: Vec<&str> = all.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["local/gemma4", "llama.cpp/qwen3-8b", "gemini-4", "claude/opus", "codex/gpt-6.4"]);
        assert!(!all[0].cloud && !all[1].cloud && all[2].cloud && all[3].cloud && all[4].cloud);

        let claude_only = list_all_models(&env, &scratch.0, &["claude".into()]).unwrap();
        assert_eq!(claude_only.len(), 1);
        assert_eq!(claude_only[0].id, "claude/opus");

        let codex_only = list_all_models(&env, &scratch.0, &["codex".into()]).unwrap();
        assert_eq!(codex_only.len(), 1);
        assert_eq!(codex_only[0].id, "codex/gpt-6.4");

        llama.close();
    }

    #[test]
    fn default_routes_private_local_coding_cloud_and_overflows_unclassified_busy_local() {
        let llama = Server::start("127.0.0.1:0".parse().unwrap(), |req, responder| {
            if req.path == "/v1/models" {
                responder.json(200, &json!({ "data": [{ "id": "qwen3-8b", "name": "Qwen3 8B", "meta": { "n_ctx_train": 65536 } }] }));
            } else {
                let mut stream = responder.event_stream().unwrap();
                let chunk = json!({ "choices": [{ "delta": { "content": "FROM_LOCAL" }, "finish_reason": null }] });
                let done = json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] });
                let _ = stream.write(&format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n"));
            }
        })
        .unwrap();
        let scratch = EngineScratch::new(None);
        let fake_codex = scratch.0.join("fake-codex");
        write_exec(
            &fake_codex,
            r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"id": rid, "result": {}}), flush=True)
    elif m == "model/list":
        print(json.dumps({"id": rid, "result": {"data": [{"id": "gpt-6.4", "displayName": "GPT-6.4", "isDefault": True}]}}), flush=True)
    elif m == "thread/start":
        print(json.dumps({"id": rid, "result": {"thread": {"id": "th_overflow"}}}), flush=True)
    elif m == "turn/start":
        print(json.dumps({"id": rid, "result": {"turn": {"id": "tu_1"}}}), flush=True)
        print(json.dumps({"method": "item/agentMessage/delta", "params": {"itemId": "m1", "delta": "FROM_CLOUD_CODEX"}}), flush=True)
        print(json.dumps({"method": "turn/completed", "params": {"turn": {"id": "tu_1", "status": "completed"}}}), flush=True)
"#,
        );
        let env = Env::from([
            ("GHOST_AGENT".into(), "/nonexistent/agy".into()),
            ("GHOST_CLAUDE".into(), "/nonexistent/claude".into()),
            ("GHOST_CODEX".into(), fake_codex.to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), format!("http://{}", llama.address)),
            ("LITERT_LM_BASE_URL".into(), "none".into()),
            ("XDG_STATE_HOME".into(), scratch.0.join("state").to_string_lossy().into_owned()),
            ("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
        ]);
        let answerer = GhostAnswerer::new(env.clone(), scratch.0.clone(), None, None, None);
        assert_eq!(answerer.answering().unwrap().runtime.as_deref(), Some("local"));

        let conv = scratch.0.join("conv");
        std::fs::create_dir_all(&conv).unwrap();
        let ask = |lane: &str, route: RoutePreference| {
            let input = PassInput {
                prompt: "Prompt".into(),
                lane: lane.into(),
                route,
                history: Vec::new(),
                log: None,
                persona: "Brief.".into(),
                cwd: conv.clone(),
                env: env.clone(),
                steer: Default::default(),
                abort: Abort::new(),
                elicit: Arc::new(|_| ElicitationReply::Cancel),
            };
            let mut said = String::new();
            answerer
                .turn(&input, &mut |ev| {
                    if let PassEvent::Text { delta, .. } = ev {
                        said.push_str(&delta);
                    }
                })
                .unwrap();
            said
        };

        // 1. Coding/complex query (`RoutePreference::Cloud`) jumps straight to cloud even while `local` is idle and first in `modelOrder`.
        assert_eq!(ask("l2", RoutePreference::Cloud), "FROM_CLOUD_CODEX");

        // 2. While another lane occupies `local`:
        answerer.active_local_turns.fetch_add(1, Ordering::Relaxed);
        // - Unclassified (`Auto`) aside overflows to cloud so it stays responsive.
        assert_eq!(ask("l3", RoutePreference::Auto), "FROM_CLOUD_CODEX");
        // - Private/confidential (`Local`) query stays strictly on `local` and NEVER leaks to cloud!
        assert_eq!(ask("l4", RoutePreference::Local), "FROM_LOCAL");
        answerer.active_local_turns.fetch_sub(1, Ordering::Relaxed);

        // 3. Explicit pin (`ghost model local`) overrides `RoutePreference::Cloud`.
        answerer.choose_model(Some("local".into()));
        assert_eq!(ask("l5", RoutePreference::Cloud), "FROM_LOCAL");

        answerer.shut_down();
        llama.close();
    }
}
