//! Multi-runtime, multi-account conversational answerer:
//! routes each pass across the pure-Rust local three-tool agent
//! ([`LocalBackend`]: `omarchy-local-ai`, `litert-lm`, or standalone `llama.cpp`),
//! Omarchy's installed agent CLIs — `agy` ACP ([`AgyBackend`]), Claude Code
//! `stream-json` ([`ClaudeBackend`]), and Codex `app-server`
//! ([`CodexBackend`]) — with per-account subscription targeting and automatic
//! intra-provider failover, plus opt-in pure-Rust HTTP API-key accounts
//! ([`ApiBackend`]: Anthropic, OpenAI, Gemini, OpenRouter, DeepSeek, Fireworks,
//! or custom OpenAI/Anthropic-compatible URLs), walking `modelOrder` (default
//! `local → agy → claude → codex`; API keys stay opt-in) while decision
//! classification runs directly in Rust via [`DecisionClient`].
use crate::abort::Abort;
use crate::accounts::{AccountSummary, SubAccount, api_account_has_key, find_api_account, find_sub_account, list_api_accounts, list_sub_accounts};
use crate::agy_turn::{AgyBackend, find_agent, has_session_for as has_agy_session, list_agent_models};
use crate::api_turn::{ApiBackend, list_all_api_models};
use crate::claude_turn::{ClaudeBackend, find_claude, has_session_for as has_claude_session, list_claude_models};
use crate::codex_turn::{CodexBackend, find_codex, has_session_for as has_codex_session, list_codex_models};
use crate::decision::{DecisionRequest, DecisionResponse};
use crate::decision_client::DecisionClient;
use crate::env::Env;
use crate::local_turn::{LocalBackend, LocalChoice};
use crate::quota::{
    DEFAULT_ORDER, OrderEntry, QuotaStatus, QuotaTracker, RuntimeKind, RuntimeSummary, default_order_entries, looks_like_quota_error,
    signed_out_runtime,
};
use crate::turn::{
    Answerer, Answering, NO_MODEL, PassEvent, PassInput, RoutePreference, RuntimeSnapshot, conversation_messages_raw, handoff_context,
    handoff_context_from_entries,
};
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const HANDOFF_MAX_CHARS: usize = 16_000;

/// One conversational model returned by `ghost model list` and `GET /api/ghost/models`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    pub name: String,
    pub cloud: bool,
    pub runtime: String,
    pub auth: &'static str,
    pub context: Option<u64>,
}

/// Parsed routing target for `"model"` in `config.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelTarget<'a> {
    /// Automatic default (`None` / `"default"`): walk `modelOrder` skipping unavailable/exhausted targets.
    Default,
    /// Strictly local auto (`"local"`).
    LocalAuto,
    /// Strictly one Omarchy local/paired recipe (`"local/<recipe>"`).
    LocalOmarchy(&'a str),
    /// Strictly one LiteRT-LM OpenAI model (`"litert-lm/<id>"`).
    LocalLiteRt(&'a str),
    /// Strictly one standalone `llama.cpp` chat model (`"llama.cpp/<id>"`).
    LocalLlama(&'a str),
    /// Subscription CLI provider, optionally pinned to one account (`<rt>@<acct>`) and/or model (`/<model>`).
    Sub { runtime: RuntimeKind, account_id: Option<&'a str>, model_id: Option<&'a str> },
    /// Pure-Rust HTTP API-key account (`"api:<id>"` or `"api:<id>/<model>"`).
    Api { account_id: &'a str, model_id: Option<&'a str> },
}

fn parse_sub_prefix(raw: &str) -> Option<(RuntimeKind, Option<&str>, Option<&str>)> {
    let (head, model) = match raw.split_once('/') {
        Some((h, m)) if !m.is_empty() => (h, Some(m)),
        Some(_) => return None,
        None => (raw, None),
    };
    let (rt_str, acct) = match head.split_once('@') {
        Some((r, a)) if !a.is_empty() => (r, Some(a)),
        Some(_) => return None,
        None => (head, None),
    };
    let rt = RuntimeKind::parse(rt_str).filter(|r| r.is_cloud())?;
    Some((rt, acct, model))
}

fn classify(chosen: Option<&str>) -> ModelTarget<'_> {
    let Some(raw) = chosen else {
        return ModelTarget::Default;
    };
    if raw == "local" {
        return ModelTarget::LocalAuto;
    }
    if let Some(recipe) = raw.strip_prefix("local/") {
        return ModelTarget::LocalOmarchy(recipe);
    }
    if let Some(id) = raw.strip_prefix("litert-lm/") {
        return ModelTarget::LocalLiteRt(id);
    }
    if let Some(id) = raw.strip_prefix("llama.cpp/") {
        return ModelTarget::LocalLlama(id);
    }
    if let Some(rest) = raw.strip_prefix("api:") {
        return match rest.split_once('/') {
            Some((id, model)) if !id.is_empty() && !model.is_empty() => ModelTarget::Api { account_id: id, model_id: Some(model) },
            _ => ModelTarget::Api { account_id: rest, model_id: None },
        };
    }
    if let Some((runtime, account_id, model_id)) = parse_sub_prefix(raw) {
        return ModelTarget::Sub { runtime, account_id, model_id };
    }
    ModelTarget::Sub { runtime: RuntimeKind::Agy, account_id: None, model_id: Some(raw) }
}

/// List all available conversational models on this machine across installed runtimes:
/// local (`omarchy-local-ai`, `litert-lm`, standalone `llama.cpp`), `agy`, `claude`, `codex`,
/// and configured pure-Rust API-key accounts (`api:<id>/<model>`).
pub fn list_all_models(env: &Env, home: &Path, search: &[String]) -> Result<Vec<ListedModel>, String> {
    let local_models: Vec<ListedModel> = LocalBackend::new(env.clone(), home.to_path_buf())
        .list_models()
        .into_iter()
        .map(|m| ListedModel { id: m.id, name: m.name, cloud: false, runtime: "local".to_string(), auth: "local", context: m.context })
        .collect();

    let (agy_res, claude_res, codex_res, api_models) = std::thread::scope(|s| {
        let agy_h = s.spawn(|| find_agent(env).map(|_| list_agent_models(env, &[])));
        let claude_h = s.spawn(|| find_claude(env).map(|_| list_claude_models(env)));
        let codex_h = s.spawn(|| find_codex(env).map(|_| list_codex_models(env)));
        let api_h = s.spawn(|| list_all_api_models(env, home));
        (agy_h.join().unwrap_or(None), claude_h.join().unwrap_or(None), codex_h.join().unwrap_or(None), api_h.join().unwrap_or_default())
    });

    let mut combined = local_models;
    let mut first_err: Option<String> = None;

    if let Some(res) = agy_res {
        match res {
            Ok(list) => {
                for m in list {
                    combined.push(ListedModel { id: m.id, name: m.name, cloud: true, runtime: "agy".to_string(), auth: "sub", context: None });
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
                    combined.push(ListedModel { id: m.id, name: m.name, cloud: true, runtime: "claude".to_string(), auth: "sub", context: None });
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
                    combined.push(ListedModel { id: m.id, name: m.name, cloud: true, runtime: "codex".to_string(), auth: "sub", context: None });
                }
            }
            Err(err) => {
                first_err.get_or_insert(err);
            }
        }
    }
    for m in api_models {
        combined.push(ListedModel { id: m.id, name: m.name, cloud: true, runtime: m.runtime, auth: "api", context: m.context });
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
            let hay = format!("{} {} {} {} {where_word}", m.id, m.name, m.runtime, m.auth).to_ascii_lowercase();
            search.iter().all(|term| hay.contains(&term.to_ascii_lowercase()))
        })
        .collect())
}

/// Whether this machine has any local model, installed agent CLI (`agy`, `claude`, `codex`),
/// or configured API-key account with a key.
pub fn has_any_model(env: &Env, home: &Path) -> bool {
    if find_agent(env).is_some() || find_claude(env).is_some() || find_codex(env).is_some() {
        return true;
    }
    if list_api_accounts(env, home).iter().any(|a| api_account_has_key(env, home, a)) {
        return true;
    }
    LocalBackend::new(env.clone(), home.to_path_buf()).answering(LocalChoice::Auto, None).is_some()
}

#[derive(Clone, Debug)]
enum Candidate {
    Local,
    Sub { runtime: RuntimeKind, account: SubAccount },
    Api(String),
}

impl Candidate {
    fn is_cloud(&self) -> bool {
        !matches!(self, Self::Local)
    }

    fn label(&self, env: &Env, home: &Path) -> String {
        match self {
            Self::Local => "Local".to_string(),
            Self::Sub { runtime, account } => {
                let subs = list_sub_accounts(env, home, *runtime);
                if subs.len() > 1 { format!("{} ({})", runtime.display_name(), account.label) } else { runtime.display_name().to_string() }
            }
            Self::Api(id) => find_api_account(env, home, id).map_or_else(|| format!("api:{id}"), |a| format!("{} (API)", a.label)),
        }
    }

    fn dedup_key(&self) -> String {
        match self {
            Self::Local => "local".to_string(),
            Self::Sub { runtime, account } => format!("{}@{}", runtime.as_str(), account.id),
            Self::Api(id) => format!("api:{id}"),
        }
    }
}

/// Composes the local three-tool backend, `agy` ACP, Claude Code `stream-json`,
/// Codex `app-server`, pure-Rust HTTP API-key accounts, Omarchy per-account quota
/// tracking, and the pure-Rust decision engine.
pub struct GhostAnswerer {
    env: Env,
    owner_home: PathBuf,
    named: Mutex<Option<String>>,
    order: Mutex<Vec<OrderEntry>>,
    local: LocalBackend,
    agy: AgyBackend,
    claude: ClaudeBackend,
    codex: CodexBackend,
    api: ApiBackend,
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
    pub fn new(env: Env, owner_home: PathBuf, model: Option<String>, model_order: Option<Vec<OrderEntry>>, decision_model: Option<String>) -> Self {
        let decisions = Arc::new(DecisionClient::new(env.clone(), owner_home.clone(), decision_model));
        let local = LocalBackend::new(env.clone(), owner_home.clone()).with_decisions(Arc::clone(&decisions));
        let agy = AgyBackend::new(env.clone(), owner_home.clone());
        let claude = ClaudeBackend::new(env.clone(), owner_home.clone());
        let codex = CodexBackend::new(env.clone());
        let api = ApiBackend::new(env.clone(), owner_home.clone()).with_decisions(Arc::clone(&decisions));
        let quota = QuotaTracker::new(env.clone(), owner_home.clone());
        let order = model_order.filter(|o| !o.is_empty()).unwrap_or_else(default_order_entries);
        Self {
            env,
            owner_home,
            named: Mutex::new(model),
            order: Mutex::new(order),
            local,
            agy,
            claude,
            codex,
            api,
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

    /// Order subscription accounts for `rt`: Omarchy-active ready account first, then other ready accounts
    /// by remaining quota descending (stable registry order on ties), then exhausted/signed-out accounts.
    fn ordered_sub_accounts(&self, rt: RuntimeKind) -> Vec<(SubAccount, QuotaStatus)> {
        let mut items: Vec<(usize, SubAccount, QuotaStatus)> = list_sub_accounts(&self.env, &self.owner_home, rt)
            .into_iter()
            .enumerate()
            .map(|(idx, acct)| {
                let st = self.quota.account_status(rt, &acct.id);
                (idx, acct, st)
            })
            .collect();
        items.sort_by_key(|(idx, acct, st)| {
            let held = u8::from(st.exhausted || st.signed_out);
            let active_rank = u8::from(!acct.omarchy_active);
            let inv_pct = 100u8.saturating_sub(st.remaining_percent.unwrap_or(50));
            (held, active_rank, inv_pct, *idx)
        });
        items.into_iter().map(|(_, acct, st)| (acct, st)).collect()
    }

    /// Ordered candidate targets for automatic default mode: installed, signed-in, non-exhausted
    /// targets first (expanding provider entries across all their subscription accounts, and honoring
    /// explicit `<rt>@<acct>` and opt-in `api:<id>` entries in `modelOrder`), falling back to held
    /// candidates only if every configured target appears exhausted/signed-out.
    fn default_candidates(&self) -> Vec<Candidate> {
        let order = self.order.lock().unwrap().clone();
        let mut ready = Vec::new();
        let mut held = Vec::new();
        let mut seen = HashSet::new();

        for entry in order {
            match entry {
                OrderEntry::Local => {
                    if self.runtime_available(RuntimeKind::Local) && seen.insert("local".to_string()) {
                        ready.push(Candidate::Local);
                    }
                }
                OrderEntry::Runtime(rt) => {
                    if !self.runtime_available(rt) {
                        continue;
                    }
                    for (acct, st) in self.ordered_sub_accounts(rt) {
                        let cand = Candidate::Sub { runtime: rt, account: acct };
                        if !seen.insert(cand.dedup_key()) {
                            continue;
                        }
                        if st.exhausted || st.signed_out {
                            held.push(cand);
                        } else {
                            ready.push(cand);
                        }
                    }
                }
                OrderEntry::SubAccount { runtime, account_id } => {
                    if !self.runtime_available(runtime) {
                        continue;
                    }
                    let Some(acct) = find_sub_account(&self.env, &self.owner_home, runtime, &account_id) else {
                        continue;
                    };
                    let st = self.quota.account_status(runtime, &acct.id);
                    let cand = Candidate::Sub { runtime, account: acct };
                    if !seen.insert(cand.dedup_key()) {
                        continue;
                    }
                    if st.exhausted || st.signed_out {
                        held.push(cand);
                    } else {
                        ready.push(cand);
                    }
                }
                OrderEntry::ApiAccount(id) => {
                    let Some(acct) = find_api_account(&self.env, &self.owner_home, &id) else {
                        continue;
                    };
                    if !api_account_has_key(&self.env, &self.owner_home, &acct) {
                        continue;
                    }
                    let st = self.quota.api_status(&id);
                    let cand = Candidate::Api(id);
                    if !seen.insert(cand.dedup_key()) {
                        continue;
                    }
                    if st.exhausted {
                        held.push(cand);
                    } else {
                        ready.push(cand);
                    }
                }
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

    fn reload_lane_history(&self, input: &PassInput) -> Vec<serde_json::Value> {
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
        if let Some(cached) = &input.log {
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
        }
    }

    fn with_reloaded_history(&self, input: &PassInput) -> Option<PassInput> {
        if !input.history.is_empty() {
            return None;
        }
        let reloaded = self.reload_lane_history(input);
        if reloaded.is_empty() {
            return None;
        }
        Some(PassInput {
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
        })
    }

    fn run_local_with_history(&self, choice: LocalChoice<'_>, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let _active = ActiveGuard::enter(&self.active_local_turns);
        if let Some(with_history) = self.with_reloaded_history(input) {
            return self.local.turn(choice, &with_history, on_event);
        }
        self.local.turn(choice, input, on_event)
    }

    fn run_api_with_history(
        &self,
        account_id: &str,
        model_id: Option<&str>,
        input: &PassInput,
        on_event: &mut dyn FnMut(PassEvent),
    ) -> Result<(), String> {
        if let Some(with_history) = self.with_reloaded_history(input) {
            return self.api.turn(account_id, model_id, &with_history, on_event);
        }
        self.api.turn(account_id, model_id, input, on_event)
    }

    fn run_sub(
        &self,
        rt: RuntimeKind,
        account: Option<&SubAccount>,
        model_id: Option<&str>,
        input: &PassInput,
        on_event: &mut dyn FnMut(PassEvent),
    ) -> Result<(), String> {
        let prompt = self.cli_prompt(rt, input);
        match rt {
            RuntimeKind::Agy => self.agy.turn_with_prompt(model_id, account, &prompt, input, on_event),
            RuntimeKind::Claude => self.claude.turn_for_account(model_id, account, &prompt, input, on_event),
            RuntimeKind::Codex => self.codex.turn_for_account(model_id, account, &prompt, input, on_event),
            RuntimeKind::Local => self.run_local_with_history(LocalChoice::Auto, input, on_event),
        }
    }

    fn run_candidate(&self, cand: &Candidate, model_id: Option<&str>, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        match cand {
            Candidate::Local => self.run_local_with_history(LocalChoice::Auto, input, on_event),
            Candidate::Sub { runtime, account } => self.run_sub(*runtime, Some(account), model_id, input, on_event),
            Candidate::Api(id) => self.run_api_with_history(id, model_id, input, on_event),
        }
    }

    fn record_candidate_failure(&self, cand: &Candidate, err: &str) -> Option<&'static str> {
        match cand {
            Candidate::Local => None,
            Candidate::Sub { runtime, account } => {
                if looks_like_quota_error(err) {
                    self.quota.record_account_exhausted(*runtime, &account.id, None);
                    Some("quota reached")
                } else if signed_out_runtime(err) == Some(*runtime) {
                    self.quota.record_signed_out(*runtime);
                    Some("is not signed in")
                } else {
                    None
                }
            }
            Candidate::Api(id) => {
                if looks_like_quota_error(err) {
                    self.quota.record_api_exhausted(id, None);
                    Some("quota reached")
                } else {
                    None
                }
            }
        }
    }

    fn run_candidates_with_failover(
        &self,
        candidates: &[Candidate],
        model_id: Option<&str>,
        input: &PassInput,
        on_event: &mut dyn FnMut(PassEvent),
    ) -> Result<(), String> {
        for (idx, cand) in candidates.iter().enumerate() {
            let mut saw_output = false;
            let mut wrapped = |ev: PassEvent| {
                if matches!(ev, PassEvent::Text { .. } | PassEvent::ToolStart { .. } | PassEvent::Taken(_)) {
                    saw_output = true;
                }
                on_event(ev);
            };
            match self.run_candidate(cand, model_id, input, &mut wrapped) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let why = self.record_candidate_failure(cand, &err);
                    if let Some(why) = why
                        && !saw_output
                        && !input.abort.is_aborted()
                        && let Some(next) = candidates.get(idx + 1)
                    {
                        on_event(PassEvent::Thinking {
                            block: "load".to_string(),
                            delta: format!(
                                "{} {why}; switching to {}…",
                                cand.label(&self.env, &self.owner_home),
                                next.label(&self.env, &self.owner_home)
                            ),
                        });
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        Err(NO_MODEL.to_string())
    }

    fn answering_for_sub(&self, rt: RuntimeKind, account: Option<&SubAccount>, model_id: Option<&str>, chosen: Option<String>) -> Option<Answering> {
        let quota_tier = match account {
            Some(a) => self.quota.account_status(rt, &a.id).tier.or_else(|| a.plan.clone()),
            None => self.quota.status(rt).tier,
        };
        match rt {
            RuntimeKind::Local => self.local.answering(LocalChoice::Auto, chosen),
            RuntimeKind::Agy => self.agy.answering(model_id, chosen, quota_tier, account),
            RuntimeKind::Claude => self.claude.answering(model_id, chosen, quota_tier, account),
            RuntimeKind::Codex => self.codex.answering(model_id, chosen, quota_tier, account),
        }
    }

    fn answering_for_candidate(&self, cand: &Candidate, chosen: Option<String>) -> Option<Answering> {
        match cand {
            Candidate::Local => self.local.answering(LocalChoice::Auto, chosen),
            Candidate::Sub { runtime, account } => self.answering_for_sub(*runtime, Some(account), None, chosen),
            Candidate::Api(id) => self.api.answering(id, None, chosen),
        }
    }

    /// Build `runtimes` (ordered by provider appearance in `modelOrder`, keeping all 4 built-in runtimes
    /// representable) and unified flat `accounts` list (all subscription accounts + all API-key accounts).
    fn build_snapshot(&self) -> RuntimeSnapshot {
        let order = self.order.lock().unwrap().clone();
        let chosen = self.named.lock().unwrap().clone();
        let mut local_auto: Option<Option<Answering>> = None;

        // Collect unique runtime kinds in the order they appear in `modelOrder` (keeping existing shape).
        let mut rt_order: Vec<RuntimeKind> = Vec::new();
        for entry in &order {
            if let Some(rt) = entry.runtime_kind()
                && !rt_order.contains(&rt)
            {
                rt_order.push(rt);
            }
        }
        // Build per-runtime summaries with nested subscription accounts.
        let mut all_accounts: Vec<AccountSummary> = Vec::new();
        let mut summaries: Vec<RuntimeSummary> = Vec::new();
        let mut sub_accounts_by_rt: std::collections::HashMap<RuntimeKind, Vec<SubAccount>> = std::collections::HashMap::new();

        for rt in DEFAULT_ORDER {
            if rt.is_cloud() {
                sub_accounts_by_rt.insert(rt, list_sub_accounts(&self.env, &self.owner_home, rt));
            }
        }

        for rt in rt_order {
            let available = match rt {
                RuntimeKind::Local => local_auto.get_or_insert_with(|| self.local.answering(LocalChoice::Auto, None)).is_some(),
                RuntimeKind::Agy => find_agent(&self.env).is_some(),
                RuntimeKind::Claude => find_claude(&self.env).is_some(),
                RuntimeKind::Codex => find_codex(&self.env).is_some(),
            };
            if !rt.is_cloud() {
                summaries.push(RuntimeSummary {
                    id: rt,
                    available,
                    active: false,
                    exhausted: false,
                    signed_out: false,
                    remaining_percent: None,
                    resets_at: None,
                    tier: None,
                    accounts: Vec::new(),
                });
                continue;
            }
            let subs = sub_accounts_by_rt.get(&rt).cloned().unwrap_or_default();
            let mut acct_summaries = Vec::with_capacity(subs.len());
            for sub in &subs {
                let st = self.quota.account_status(rt, &sub.id);
                let plan = st.tier.clone().or_else(|| sub.plan.clone());
                acct_summaries.push(AccountSummary {
                    target: sub.target(),
                    id: sub.id.clone(),
                    provider: rt.as_str().to_string(),
                    label: sub.label.clone(),
                    auth: "sub",
                    protocol: None,
                    base_url: None,
                    default_model: None,
                    email: sub.email.clone(),
                    plan,
                    primary: sub.primary,
                    omarchy_managed: sub.omarchy_managed,
                    available,
                    active: false,
                    exhausted: available && st.exhausted,
                    signed_out: available && st.signed_out,
                    remaining_percent: st.remaining_percent,
                    resets_at: st.resets_at,
                });
            }
            // Roll up runtime-level availability from its subscription accounts:
            // exhausted/signedOut ONLY when EVERY subscription account for this provider is so.
            let best_ready = acct_summaries.iter().filter(|a| a.ready()).max_by_key(|a| (a.remaining_percent.unwrap_or(50), u8::from(a.primary)));
            let fallback_acct = acct_summaries.first();
            let (exhausted, signed_out, remaining_percent, resets_at, tier) = if !available {
                let st = self.quota.status(rt);
                (false, false, st.remaining_percent, st.resets_at, st.tier)
            } else if let Some(best) = best_ready {
                (false, false, best.remaining_percent, best.resets_at.clone(), best.plan.clone())
            } else if !acct_summaries.is_empty() {
                let all_signed_out = acct_summaries.iter().all(|a| a.signed_out);
                let all_exhausted = !all_signed_out && acct_summaries.iter().all(|a| a.exhausted || a.signed_out);
                let first = fallback_acct.unwrap();
                (all_exhausted, all_signed_out, first.remaining_percent, first.resets_at.clone(), first.plan.clone())
            } else {
                let st = self.quota.status(rt);
                (st.exhausted, st.signed_out, st.remaining_percent, st.resets_at, st.tier)
            };

            all_accounts.extend(acct_summaries.clone());
            summaries.push(RuntimeSummary {
                id: rt,
                available,
                active: false,
                exhausted,
                signed_out,
                remaining_percent,
                resets_at,
                tier,
                accounts: acct_summaries,
            });
        }

        // Also include subscription accounts for any cloud runtime omitted from custom `modelOrder`,
        // plus every configured API-key account in `all_accounts`.
        for rt in DEFAULT_ORDER.into_iter().filter(|r| r.is_cloud()) {
            if summaries.iter().any(|s| s.id == rt) {
                continue;
            }
            let available = self.runtime_available(rt);
            for sub in sub_accounts_by_rt.get(&rt).cloned().unwrap_or_default() {
                let st = self.quota.account_status(rt, &sub.id);
                all_accounts.push(AccountSummary {
                    target: sub.target(),
                    id: sub.id.clone(),
                    provider: rt.as_str().to_string(),
                    label: sub.label.clone(),
                    auth: "sub",
                    protocol: None,
                    base_url: None,
                    default_model: None,
                    email: sub.email.clone(),
                    plan: st.tier.or(sub.plan),
                    primary: sub.primary,
                    omarchy_managed: sub.omarchy_managed,
                    available,
                    active: false,
                    exhausted: available && st.exhausted,
                    signed_out: available && st.signed_out,
                    remaining_percent: st.remaining_percent,
                    resets_at: st.resets_at,
                });
            }
        }
        for api_acct in list_api_accounts(&self.env, &self.owner_home) {
            let has_key = api_account_has_key(&self.env, &self.owner_home, &api_acct);
            let st = self.quota.api_status(&api_acct.id);
            all_accounts.push(AccountSummary {
                target: api_acct.target(),
                id: api_acct.id.clone(),
                provider: api_acct.provider.clone(),
                label: api_acct.label.clone(),
                auth: "api",
                protocol: Some(api_acct.protocol.as_str()),
                base_url: Some(api_acct.base_url.clone()),
                default_model: api_acct.default_model.clone(),
                email: None,
                plan: None,
                primary: false,
                omarchy_managed: false,
                available: has_key,
                active: false,
                exhausted: has_key && st.exhausted,
                signed_out: !has_key,
                remaining_percent: st.remaining_percent,
                resets_at: st.resets_at,
            });
        }

        // Resolve currently active target & `Answering` summary.
        let mut active_rt: Option<RuntimeKind> = None;
        let mut active_account_target: Option<String> = None;
        let model = match classify(chosen.as_deref()) {
            ModelTarget::Default => {
                let selected = self.default_candidates().into_iter().next();
                match selected {
                    Some(Candidate::Local) => {
                        active_rt = Some(RuntimeKind::Local);
                        local_auto.take().flatten().or_else(|| self.local.answering(LocalChoice::Auto, None))
                    }
                    Some(Candidate::Sub { runtime, account }) => {
                        active_rt = Some(runtime);
                        active_account_target = Some(account.target());
                        self.answering_for_sub(runtime, Some(&account), None, None)
                    }
                    Some(Candidate::Api(id)) => {
                        active_account_target = Some(format!("api:{id}"));
                        self.api.answering(&id, None, None)
                    }
                    None => None,
                }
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
                if ans.is_some() {
                    active_rt = Some(RuntimeKind::Local);
                }
                ans
            }
            ModelTarget::LocalOmarchy(recipe) => {
                let ans = self.local.answering(LocalChoice::Omarchy(recipe), chosen.clone());
                if ans.is_some() {
                    active_rt = Some(RuntimeKind::Local);
                }
                ans
            }
            ModelTarget::LocalLiteRt(id) => {
                let ans = self.local.answering(LocalChoice::LiteRt(id), chosen.clone());
                if ans.is_some() {
                    active_rt = Some(RuntimeKind::Local);
                }
                ans
            }
            ModelTarget::LocalLlama(id) => {
                let ans = self.local.answering(LocalChoice::Llama(id), chosen.clone());
                if ans.is_some() {
                    active_rt = Some(RuntimeKind::Local);
                }
                ans
            }
            ModelTarget::Sub { runtime, account_id, model_id } => {
                let avail = self.runtime_available(runtime);
                let picked_acct = match account_id {
                    Some(aid) => find_sub_account(&self.env, &self.owner_home, runtime, aid),
                    None => self.ordered_sub_accounts(runtime).into_iter().next().map(|(a, _)| a),
                };
                if avail && (account_id.is_none() || picked_acct.is_some()) {
                    active_rt = Some(runtime);
                    if let Some(a) = &picked_acct {
                        active_account_target = Some(a.target());
                    }
                    self.answering_for_sub(runtime, picked_acct.as_ref(), model_id, chosen.clone())
                } else {
                    None
                }
            }
            ModelTarget::Api { account_id, model_id } => {
                let ans = self.api.answering(account_id, model_id, chosen.clone());
                if ans.is_some() {
                    active_account_target = Some(format!("api:{account_id}"));
                }
                ans
            }
        };

        if let Some(rt) = active_rt
            && let Some(entry) = summaries.iter_mut().find(|s| s.id == rt)
        {
            entry.active = true;
        }
        if let Some(target) = &active_account_target {
            for acct in &mut all_accounts {
                if &acct.target == target {
                    acct.active = true;
                }
            }
            for rt in &mut summaries {
                for acct in &mut rt.accounts {
                    if &acct.target == target {
                        acct.active = true;
                    }
                }
            }
        }

        let deciding = self.decisions.deciding();
        RuntimeSnapshot { model, model_order: order, runtimes: summaries, accounts: all_accounts, deciding }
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
                        // sending a privacy-routed turn to any cloud subscription or API-key endpoint).
                        candidates.retain(|c| matches!(c, Candidate::Local));
                        if candidates.is_empty() {
                            return Err("This turn was routed to a local model for privacy, but no local model is ready (`ghost model` can choose a cloud model explicitly).".to_string());
                        }
                    }
                    RoutePreference::Cloud => {
                        // Coding, complex reasoning, or general knowledge: prefer cloud targets in
                        // `modelOrder` priority (respecting quota), falling back to `local` if none is ready.
                        candidates.sort_by_key(|c| u8::from(!c.is_cloud()));
                    }
                    RoutePreference::Auto => {
                        // If another parallel lane is already running on `local`, overflow this unclassified
                        // lane to the next available target in `modelOrder` so asides stay responsive.
                        if matches!(candidates.first(), Some(Candidate::Local))
                            && candidates.len() > 1
                            && self.active_local_turns.load(Ordering::SeqCst) > 0
                        {
                            candidates.rotate_left(1);
                        }
                    }
                }
                self.run_candidates_with_failover(&candidates, None, input, on_event)
            }
            ModelTarget::LocalAuto => self.run_local_with_history(LocalChoice::Auto, input, on_event),
            ModelTarget::LocalOmarchy(recipe) => self.run_local_with_history(LocalChoice::Omarchy(recipe), input, on_event),
            ModelTarget::LocalLiteRt(id) => self.run_local_with_history(LocalChoice::LiteRt(id), input, on_event),
            ModelTarget::LocalLlama(id) => self.run_local_with_history(LocalChoice::Llama(id), input, on_event),
            ModelTarget::Sub { runtime, account_id, model_id } => {
                if !self.runtime_available(runtime) {
                    let what = chosen.as_deref().unwrap_or(runtime.as_str());
                    return Err(match model_id {
                        Some(_) => format!(
                            "`{}` is not installed on this machine, so \"{what}\" cannot answer (`ghost model default` switches to another runtime).",
                            runtime.as_str()
                        ),
                        None => {
                            format!("`{}` is not installed on this machine (`ghost model default` switches to another runtime).", runtime.as_str())
                        }
                    });
                }
                if let Some(aid) = account_id {
                    let Some(acct) = find_sub_account(&self.env, &self.owner_home, runtime, aid) else {
                        return Err(format!(
                            "No {} account named \"{aid}\" (`ghost account list` shows available accounts).",
                            runtime.display_name()
                        ));
                    };
                    let cand = Candidate::Sub { runtime, account: acct };
                    let res = self.run_candidate(&cand, model_id, input, on_event);
                    if let Err(ref err) = res {
                        let _ = self.record_candidate_failure(&cand, err);
                    }
                    return res;
                }
                // Pinned to a provider without naming one account (e.g. `claude` or `claude/opus`):
                // stay strictly on that provider, failing over across its subscription accounts on quota/signed-out.
                let ordered = self.ordered_sub_accounts(runtime);
                let candidates: Vec<Candidate> = ordered.into_iter().map(|(account, _)| Candidate::Sub { runtime, account }).collect();
                if candidates.is_empty() {
                    let res = self.run_sub(runtime, None, model_id, input, on_event);
                    if let Err(ref err) = res
                        && looks_like_quota_error(err)
                    {
                        self.quota.record_exhausted(runtime, None);
                    }
                    return res;
                }
                self.run_candidates_with_failover(&candidates, model_id, input, on_event)
            }
            ModelTarget::Api { account_id, model_id } => {
                let res = self.run_api_with_history(account_id, model_id, input, on_event);
                if let Err(ref err) = res
                    && looks_like_quota_error(err)
                {
                    self.quota.record_api_exhausted(account_id, None);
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
                self.answering_for_candidate(&first, None)
            }
            ModelTarget::LocalAuto => self.local.answering(LocalChoice::Auto, chosen),
            ModelTarget::LocalOmarchy(recipe) => self.local.answering(LocalChoice::Omarchy(recipe), chosen.clone()),
            ModelTarget::LocalLiteRt(id) => self.local.answering(LocalChoice::LiteRt(id), chosen.clone()),
            ModelTarget::LocalLlama(id) => self.local.answering(LocalChoice::Llama(id), chosen.clone()),
            ModelTarget::Sub { runtime, account_id, model_id } => {
                let picked = match account_id {
                    Some(aid) => Some(find_sub_account(&self.env, &self.owner_home, runtime, aid)?),
                    None => self.ordered_sub_accounts(runtime).into_iter().next().map(|(a, _)| a),
                };
                self.answering_for_sub(runtime, picked.as_ref(), model_id, chosen.clone())
            }
            ModelTarget::Api { account_id, model_id } => self.api.answering(account_id, model_id, chosen.clone()),
        }
    }

    fn needs_history(&self) -> bool {
        let chosen = self.named.lock().unwrap().clone();
        match classify(chosen.as_deref()) {
            ModelTarget::Default => matches!(self.default_candidates().first(), Some(Candidate::Local | Candidate::Api(_))),
            ModelTarget::LocalAuto
            | ModelTarget::LocalOmarchy(_)
            | ModelTarget::LocalLiteRt(_)
            | ModelTarget::LocalLlama(_)
            | ModelTarget::Api { .. } => true,
            ModelTarget::Sub { .. } => false,
        }
    }

    fn choose_model(&self, named: Option<String>) {
        *self.named.lock().unwrap() = named;
    }

    fn model_order(&self) -> Vec<OrderEntry> {
        self.order.lock().unwrap().clone()
    }

    fn choose_model_order(&self, order: Option<Vec<OrderEntry>>) {
        *self.order.lock().unwrap() = order.filter(|o| !o.is_empty()).unwrap_or_else(default_order_entries);
    }

    fn runtimes(&self) -> Vec<RuntimeSummary> {
        self.build_snapshot().runtimes
    }

    fn accounts(&self) -> Vec<AccountSummary> {
        self.build_snapshot().accounts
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
        self.build_snapshot()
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
    fn default_prefers_frontier_agy_over_local_and_falls_back_to_local_when_cloud_unavailable() {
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

        // Frontier-first default prefers `agy` over `local` when both are available.
        let ans = answerer.answering().unwrap();
        assert!(ans.cloud);
        assert_eq!(ans.runtime.as_deref(), Some("agy"));
        assert_eq!(ans.chosen, None);
        assert!(!answerer.needs_history());

        // Explicit pin (`ghost model local`) selects `local` and runs locally.
        answerer.choose_model(Some("local".into()));
        let pinned_local = answerer.answering().unwrap();
        assert!(!pinned_local.cloud);
        assert_eq!(pinned_local.runtime.as_deref(), Some("local"));
        assert_eq!(pinned_local.name.as_deref(), Some("QWEN"));
        assert_eq!(pinned_local.chosen.as_deref(), Some("local"));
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

        // When cloud runtimes are unavailable/offline, automatic default falls back to `local` as last resort.
        std::fs::remove_file(&fake_agy).unwrap();
        answerer.choose_model(None);
        let offline_fallback = answerer.answering().unwrap();
        assert!(!offline_fallback.cloud);
        assert_eq!(offline_fallback.runtime.as_deref(), Some("local"));
        assert_eq!(offline_fallback.name.as_deref(), Some("QWEN"));
        assert_eq!(offline_fallback.chosen, None);
        assert!(answerer.needs_history());

        // If `local` is explicitly pinned when no local model is ready, fail closed without silently escalating to cloud.
        write_exec(&fake_agy, "#!/bin/sh\nif [ \"$1\" = models ]; then printf 'gemini-4\\tGemini 4\\n'; exit 0; fi\nexit 1\n");
        std::fs::remove_file(scratch.0.join(".local/state/omarchy/agent-local/status.json")).unwrap();
        answerer.choose_model(Some("local".into()));
        assert_eq!(answerer.answering(), None);
        let err = answerer.turn(&input, &mut |_| {}).unwrap_err();
        assert!(err.contains("No local model is ready"), "{err}");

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
        answerer.choose_model_order(Some(vec![OrderEntry::Runtime(RuntimeKind::Codex), OrderEntry::Runtime(RuntimeKind::Claude)]));
        assert_eq!(answerer.model_order(), vec![OrderEntry::Runtime(RuntimeKind::Codex), OrderEntry::Runtime(RuntimeKind::Claude)]);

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

        // Pinned to Claude, the refusal is the turn's failure, and it names the platform sign-in command.
        answerer.choose_model(Some("claude".into()));
        let err = answerer.turn(&input, &mut |_| {}).unwrap_err();
        assert_eq!(err, RuntimeKind::Claude.signed_out_message());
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
        // Frontier-first default selects `codex` ahead of `local`.
        assert_eq!(answerer.answering().unwrap().runtime.as_deref(), Some("codex"));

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

        // 0. Even under frontier-first default (`codex` active), privacy-routed `RoutePreference::Local` strictly runs locally!
        assert_eq!(ask("l1", RoutePreference::Local), "FROM_LOCAL");
        assert_eq!(ask("l1c", RoutePreference::Auto), "FROM_CLOUD_CODEX");

        // 1. With custom local-first `modelOrder`, `RoutePreference::Cloud` jumps straight to cloud even while `local` is idle and first.
        answerer.choose_model_order(Some(vec![OrderEntry::Local, OrderEntry::Runtime(RuntimeKind::Codex)]));
        assert_eq!(answerer.answering().unwrap().runtime.as_deref(), Some("local"));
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

    #[test]
    fn multi_account_subscription_failover_and_opt_in_api_key_isolation() {
        let scratch = EngineScratch::new(None);
        let state_dir = scratch.0.join("state/omarchy/agents");
        let reg_dir = state_dir.join("accounts");
        let usage_dir = state_dir.join("usage");
        std::fs::create_dir_all(&reg_dir).unwrap();
        std::fs::create_dir_all(&usage_dir).unwrap();

        let primary_claude = scratch.0.join(".claude");
        let main_parked = reg_dir.join("claude/.primary");
        let sg2_home = reg_dir.join("claude/summonghost-2");
        std::fs::create_dir_all(&main_parked).unwrap();
        std::fs::create_dir_all(&sg2_home).unwrap();

        // Three Claude subscription accounts in Omarchy registry:
        // - main: 100% exhausted (0% left)
        // - summonghost: active in Omarchy, 74% left (will hit live rate limit during turn!)
        // - summonghost-2: 100% left (should receive failover with its own CLAUDE_CONFIG_DIR!)
        std::fs::write(
            reg_dir.join("claude.json"),
            json!({
                "active": "summonghost",
                "seated": "summonghost",
                "accounts": [
                    { "id": "main", "label": "Main", "primary": true, "plan": "Pro", "login": main_parked.to_string_lossy() },
                    { "id": "summonghost", "label": "SummonGhost", "primary": false, "plan": "Team 5x", "home": reg_dir.join("claude/summonghost").to_string_lossy(), "login": primary_claude.to_string_lossy() },
                    { "id": "summonghost-2", "label": "SummonGhost 2", "primary": false, "plan": "Team 5x", "home": sg2_home.to_string_lossy(), "login": sg2_home.to_string_lossy() }
                ]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            usage_dir.join("claude.json"),
            json!({
                "schemaVersion": 1,
                "tierLabel": "Team 5x",
                "limits": [{ "label": "Session (5-hour)", "percent": 0.26, "resetsAt": "2099-01-01T00:00:00Z" }],
                "accounts": [
                    { "id": "main", "active": false, "plan": "Pro", "limits": [{ "label": "Session (5-hour)", "percent": 1.0, "resetsAt": "2099-01-01T00:00:00Z" }] },
                    { "id": "summonghost", "active": true, "plan": "Team 5x", "limits": [{ "label": "Session (5-hour)", "percent": 0.26, "resetsAt": "2099-01-01T00:00:00Z" }] },
                    { "id": "summonghost-2", "active": false, "plan": "Team 5x", "limits": [{ "label": "Session (5-hour)", "percent": 0.0, "resetsAt": "2099-01-01T00:00:00Z" }] }
                ]
            })
            .to_string(),
        )
        .unwrap();

        // Fake `claude` inspects CLAUDE_CONFIG_DIR:
        // - seated (`CLAUDE_CONFIG_DIR` unset = summonghost) hits live rate limit
        // - `summonghost-2` succeeds and echoes its CLAUDE_CONFIG_DIR (and proves ANTHROPIC_API_KEY was stripped!)
        let fake_claude = scratch.0.join("fake-claude");
        write_exec(
            &fake_claude,
            r#"#!/usr/bin/env python3
import json, os, sys
cfg = os.environ.get("CLAUDE_CONFIG_DIR", "")
leaked_key = os.environ.get("ANTHROPIC_API_KEY", "")
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("type") == "control_request":
        print(json.dumps({"type":"control_response","response":{"subtype":"success","request_id":msg["request_id"],"response":{"models":[]}}}), flush=True)
    elif msg.get("type") == "user":
        if not cfg:
            print(json.dumps({"type":"result","subtype":"error_during_execution","is_error":True,"result":"You've hit your limit"}), flush=True)
        else:
            reply = f"ACCT:{os.path.basename(cfg)}:LEAK={leaked_key}"
            print(json.dumps({"type":"assistant","message":{"content":[{"type":"text","text":reply}]}}), flush=True)
            print(json.dumps({"type":"result","subtype":"success","is_error":False}), flush=True)
"#,
        );

        // Local HTTP stand-in for a pure-Rust API-key account (`api:work`).
        let api_server = Server::start("127.0.0.1:0".parse().unwrap(), |_req, responder| {
            let mut stream = responder.event_stream().unwrap();
            let _ = stream.write("data: {\"choices\":[{\"delta\":{\"content\":\"FROM_API_KEY\"}}]}\n\ndata: [DONE]\n\n");
        })
        .unwrap();

        let env = Env::from([
            ("GHOST_AGENT".into(), "/nonexistent/agy".into()),
            ("GHOST_CLAUDE".into(), fake_claude.to_string_lossy().into_owned()),
            ("GHOST_CODEX".into(), "/nonexistent/codex".into()),
            ("ANTHROPIC_API_KEY".into(), "should-never-leak-into-sub".into()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("LITERT_LM_BASE_URL".into(), "none".into()),
            ("XDG_CONFIG_HOME".into(), scratch.0.join("config").to_string_lossy().into_owned()),
            ("XDG_STATE_HOME".into(), scratch.0.join("state").to_string_lossy().into_owned()),
            ("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
        ]);

        crate::accounts::save_api_account(
            &env,
            &scratch.0,
            crate::accounts::SaveApiAccountInput {
                id: Some("work".into()),
                label: "Work API".into(),
                provider: "openai".into(),
                protocol: Some(crate::accounts::ApiProtocol::OpenAi),
                base_url: Some(format!("http://127.0.0.1:{}/v1", api_server.local_port())),
                default_model: Some("gpt-5.4".into()),
                context: None,
                env_var: None,
                api_key: Some("sk-work-test".into()),
            },
        )
        .unwrap();

        let answerer = GhostAnswerer::new(env.clone(), scratch.0.clone(), None, None, None);

        // In default mode, Omarchy-active `summonghost` is chosen first, NOT the opt-in API account!
        let before = answerer.answering().unwrap();
        assert_eq!(before.runtime.as_deref(), Some("claude"));
        assert_eq!(before.account.as_deref(), Some("summonghost"));
        assert_eq!(before.auth.as_deref(), Some("sub"));

        let conv = scratch.0.join("conv");
        std::fs::create_dir_all(&conv).unwrap();
        let make_input = |route| PassInput {
            prompt: "Hi".into(),
            lane: "main".into(),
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

        // 1. Default turn starts on `summonghost`, hits live 429, and fails over cleanly to `summonghost-2` (NOT `api:work`!)
        //    with ambient `ANTHROPIC_API_KEY` stripped.
        let mut said = String::new();
        let mut notices = Vec::new();
        answerer
            .turn(&make_input(RoutePreference::Auto), &mut |ev| match ev {
                PassEvent::Text { delta, .. } => said.push_str(&delta),
                PassEvent::Thinking { block, delta } if block == "load" => notices.push(delta),
                _ => {}
            })
            .unwrap();
        assert_eq!(said, "ACCT:summonghost-2:LEAK=");
        assert!(notices.iter().any(|n| n.contains("SummonGhost") && n.contains("SummonGhost 2")), "{notices:?}");

        // Snapshot shows Claude is STILL not exhausted overall (because `summonghost-2` is ready and now active!).
        let snap = answerer.snapshot();
        let claude_rt = snap.runtimes.iter().find(|r| r.id == RuntimeKind::Claude).unwrap();
        assert!(!claude_rt.exhausted);
        assert_eq!(claude_rt.accounts.len(), 3);
        assert!(snap.accounts.iter().any(|a| a.target == "claude@summonghost-2" && a.active));
        assert!(snap.accounts.iter().any(|a| a.target == "api:work" && a.auth == "api" && !a.active));

        // 2. Explicit switch to `api:work` runs pure-Rust HTTP turn cleanly.
        answerer.choose_model(Some("api:work".into()));
        let api_ans = answerer.answering().unwrap();
        assert_eq!(api_ans.auth.as_deref(), Some("api"));
        assert_eq!(api_ans.account.as_deref(), Some("work"));
        let mut api_said = String::new();
        answerer
            .turn(&make_input(RoutePreference::Cloud), &mut |ev| {
                if let PassEvent::Text { delta, .. } = ev {
                    api_said.push_str(&delta);
                }
            })
            .unwrap();
        assert_eq!(api_said, "FROM_API_KEY");

        // 3. Even if `api:work` is placed in `modelOrder`, a privacy-routed `RoutePreference::Local` turn NEVER leaks to it.
        answerer.choose_model(None);
        answerer.choose_model_order(Some(vec![OrderEntry::ApiAccount("work".into())]));
        let priv_err = answerer.turn(&make_input(RoutePreference::Local), &mut |_| {}).unwrap_err();
        assert!(priv_err.contains("routed to a local model for privacy"), "{priv_err}");

        answerer.shut_down();
        api_server.close();
    }
}
