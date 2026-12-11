//! Dual conversational answerer (CONTRACTS.md "What answers"): routes each
//! pass to either the pure-Rust local five-tool agent ([`LocalBackend`]:
//! `omarchy-local-ai` or standalone `llama.cpp`) or Omarchy's installed `agy`
//! binary over ACP ([`AgyBackend`]), while decision classification always runs
//! directly in Rust via [`DecisionClient`].
use crate::abort::Abort;
use crate::agy_turn::{AgyBackend, find_agent, list_agent_models};
use crate::decision::{DecisionRequest, DecisionResponse};
use crate::decision_client::DecisionClient;
use crate::env::Env;
use crate::local_turn::{LocalBackend, LocalChoice};
use crate::turn::{Answerer, Answering, NO_MODEL, PassEvent, PassInput};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// One conversational model returned by `ghost model list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    pub name: String,
    pub cloud: bool,
    pub context: Option<u64>,
}

/// Parsed routing target for `"model"` in `config.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelTarget<'a> {
    /// Automatic default (`None` / `"default"`): prefer local when configured, fall back to `agy`.
    Default,
    /// Strictly local auto (`"local"`).
    LocalAuto,
    /// Strictly one Omarchy local/paired recipe (`"local/<recipe>"`).
    LocalOmarchy(&'a str),
    /// Strictly one standalone `llama.cpp` chat model (`"llama.cpp/<id>"`).
    LocalLlama(&'a str),
    /// `agy`'s default model (`"agy"`).
    AgyDefault,
    /// One pinned `agy` model id (`"<agy-id>"`).
    AgyModel(&'a str),
}

fn classify(chosen: Option<&str>) -> ModelTarget<'_> {
    match chosen {
        None => ModelTarget::Default,
        Some("local") => ModelTarget::LocalAuto,
        Some("agy") => ModelTarget::AgyDefault,
        Some(raw) => {
            if let Some(recipe) = raw.strip_prefix("local/") {
                ModelTarget::LocalOmarchy(recipe)
            } else if let Some(id) = raw.strip_prefix("llama.cpp/") {
                ModelTarget::LocalLlama(id)
            } else {
                ModelTarget::AgyModel(raw)
            }
        }
    }
}

/// List all available conversational models on this machine: local (`omarchy-local-ai`, standalone `llama.cpp`)
/// first, then `agy` models when `agy` is installed.
pub fn list_all_models(env: &Env, home: &Path, search: &[String]) -> Result<Vec<ListedModel>, String> {
    let mut combined: Vec<ListedModel> = LocalBackend::new(env.clone(), home.to_path_buf())
        .list_models()
        .into_iter()
        .map(|m| ListedModel { id: m.id, name: m.name, cloud: false, context: m.context })
        .collect();

    if find_agent(env).is_some() {
        match list_agent_models(env, &[]) {
            Ok(agent_models) => {
                for m in agent_models {
                    combined.push(ListedModel { id: m.id, name: m.name, cloud: true, context: None });
                }
            }
            Err(err) if combined.is_empty() => return Err(err),
            Err(_) => {}
        }
    }

    if search.is_empty() {
        return Ok(combined);
    }
    Ok(combined
        .into_iter()
        .filter(|m| {
            let where_word = if m.cloud { "cloud agy" } else { "local" };
            let hay = format!("{} {} {where_word}", m.id, m.name).to_ascii_lowercase();
            search.iter().all(|term| hay.contains(&term.to_ascii_lowercase()))
        })
        .collect())
}

/// Whether this machine has any local model (`omarchy-local-ai` or reachable `llama.cpp` chat model) or `agy` installed.
pub fn has_any_model(env: &Env, home: &Path) -> bool {
    if find_agent(env).is_some() {
        return true;
    }
    LocalBackend::new(env.clone(), home.to_path_buf()).answering(LocalChoice::Auto, None).is_some()
}

/// Composes the local five-tool backend, the `agy` ACP backend, and the pure-Rust decision engine.
pub struct GhostAnswerer {
    env: Env,
    named: Mutex<Option<String>>,
    local: LocalBackend,
    agy: AgyBackend,
    decisions: DecisionClient,
}

impl GhostAnswerer {
    pub fn new(env: Env, owner_home: PathBuf, model: Option<String>, decision_model: Option<String>) -> Self {
        let local = LocalBackend::new(env.clone(), owner_home.clone());
        let agy = AgyBackend::new(env.clone(), owner_home.clone());
        let decisions = DecisionClient::new(env.clone(), owner_home, decision_model);
        Self { env, named: Mutex::new(model), local, agy, decisions }
    }

    #[cfg(test)]
    pub(crate) fn with_local(mut self, local: LocalBackend) -> Self {
        self.local = local;
        self
    }
}

impl Answerer for GhostAnswerer {
    fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let chosen = self.named.lock().unwrap().clone();
        match classify(chosen.as_deref()) {
            ModelTarget::Default => {
                if self.local.answering(LocalChoice::Auto, None).is_some() {
                    self.local.turn(LocalChoice::Auto, input, on_event)
                } else if find_agent(&self.env).is_some() {
                    self.agy.turn(None, input, on_event)
                } else {
                    Err(NO_MODEL.to_string())
                }
            }
            ModelTarget::LocalAuto => self.local.turn(LocalChoice::Auto, input, on_event),
            ModelTarget::LocalOmarchy(recipe) => self.local.turn(LocalChoice::Omarchy(recipe), input, on_event),
            ModelTarget::LocalLlama(id) => self.local.turn(LocalChoice::Llama(id), input, on_event),
            ModelTarget::AgyDefault => {
                if find_agent(&self.env).is_none() {
                    return Err("`agy` is not installed on this machine (`ghost model default` or `ghost model local` switches to a local model)."
                        .to_string());
                }
                self.agy.turn(None, input, on_event)
            }
            ModelTarget::AgyModel(id) => {
                if find_agent(&self.env).is_none() {
                    return Err(format!(
                        "`agy` is not installed on this machine, so \"{id}\" cannot answer (`ghost model default` or `ghost model local` switches to a local model)."
                    ));
                }
                self.agy.turn(Some(id), input, on_event)
            }
        }
    }

    fn answering(&self) -> Option<Answering> {
        let chosen = self.named.lock().unwrap().clone();
        match classify(chosen.as_deref()) {
            ModelTarget::Default => self.local.answering(LocalChoice::Auto, None).or_else(|| self.agy.answering(None, None)),
            ModelTarget::LocalAuto => self.local.answering(LocalChoice::Auto, chosen),
            ModelTarget::LocalOmarchy(recipe) => self.local.answering(LocalChoice::Omarchy(recipe), chosen.clone()),
            ModelTarget::LocalLlama(id) => self.local.answering(LocalChoice::Llama(id), chosen.clone()),
            ModelTarget::AgyDefault => self.agy.answering(None, chosen),
            ModelTarget::AgyModel(id) => self.agy.answering(Some(id), chosen.clone()),
        }
    }

    fn needs_history(&self) -> bool {
        let chosen = self.named.lock().unwrap().clone();
        match classify(chosen.as_deref()) {
            ModelTarget::Default => self.local.answering(LocalChoice::Auto, None).is_some(),
            ModelTarget::LocalAuto | ModelTarget::LocalOmarchy(_) | ModelTarget::LocalLlama(_) => true,
            ModelTarget::AgyDefault | ModelTarget::AgyModel(_) => false,
        }
    }

    fn choose_model(&self, named: Option<String>) {
        *self.named.lock().unwrap() = named;
    }

    fn warm_session(&self, cwd: &Path, persona: &str) {
        let chosen = self.named.lock().unwrap().clone();
        // Only warm `agy acp` if the active selection resolves to `agy`, avoiding an idle subprocess on local-first hosts.
        let agy_model = match classify(chosen.as_deref()) {
            ModelTarget::Default if self.local.answering(LocalChoice::Auto, None).is_none() => Some(None),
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
    }

    fn shut_down(&self) {
        self.agy.shut_down();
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
        std::fs::write(&fake_agy, "#!/bin/sh\nif [ \"$1\" = models ]; then printf 'gemini-4\\tGemini 4\\n'; exit 0; fi\nexit 1\n").unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let env = Env::from([
            ("GHOST_AGENT".into(), fake_agy.to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]);
        let local = LocalBackend::new(env.clone(), scratch.0.clone()).with_engine(scratch.engine(0));
        let answerer = GhostAnswerer::new(env.clone(), scratch.0.clone(), None, None).with_local(local);

        // Default prefers the configured Omarchy local model over agy.
        let ans = answerer.answering().unwrap();
        assert!(!ans.cloud);
        assert_eq!(ans.name.as_deref(), Some("QWEN"));
        assert_eq!(ans.chosen, None);
        assert!(answerer.needs_history());

        let conv = scratch.0.join("conversation");
        std::fs::create_dir_all(&conv).unwrap();
        let input = PassInput {
            prompt: "Hello".into(),
            history: Vec::new(),
            persona: "Brief.".into(),
            cwd: conv,
            env: env.clone(),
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

        // Pinning `agy` switches to cloud even though local is still configured.
        answerer.choose_model(Some("agy".into()));
        let agy_ans = answerer.answering().unwrap();
        assert!(agy_ans.cloud);
        assert_eq!(agy_ans.chosen.as_deref(), Some("agy"));
        assert!(!answerer.needs_history());

        // Pinning `local` stays strictly local and never falls back to agy when local disappears.
        std::fs::remove_file(scratch.0.join(".local/state/omarchy/agent-local/status.json")).unwrap();
        answerer.choose_model(Some("local".into()));
        assert_eq!(answerer.answering(), None);
        let err = answerer.turn(&input, &mut |_| {}).unwrap_err();
        assert!(err.contains("No local model is ready"), "{err}");

        // Switching back to default falls back to agy automatically when no local model exists.
        answerer.choose_model(None);
        let fallback = answerer.answering().unwrap();
        assert!(fallback.cloud);
        assert_eq!(fallback.chosen, None);
        assert!(!answerer.needs_history());

        local_server.close();
    }

    #[test]
    fn list_all_models_combines_local_and_agy_models_and_filters() {
        let llama = Server::start("127.0.0.1:0".parse().unwrap(), |_req, responder| {
            responder.json(200, &json!({ "data": [{ "id": "qwen3-8b", "name": "Qwen3 8B", "meta": { "n_ctx_train": 65536 } }] }));
        })
        .unwrap();
        let scratch = EngineScratch::new(Some(json!({
            "models": { "gemma4": engine_model("gemma4", "active", 11436) },
            "last": "gemma4"
        })));
        let fake_agy = scratch.0.join("fake-agy");
        std::fs::write(&fake_agy, "#!/bin/sh\nif [ \"$1\" = models ]; then printf 'gemini-4\\tGemini 4\\n'; exit 0; fi\nexit 1\n").unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let env = Env::from([
            ("GHOST_AGENT".into(), fake_agy.to_string_lossy().into_owned()),
            ("LLAMA_BASE_URL".into(), format!("http://{}", llama.address)),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]);
        let all = list_all_models(&env, &scratch.0, &[]).unwrap();
        let ids: Vec<&str> = all.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["local/gemma4", "llama.cpp/qwen3-8b", "gemini-4"]);
        assert!(!all[0].cloud && !all[1].cloud && all[2].cloud);

        let local_only = list_all_models(&env, &scratch.0, &["local".into()]).unwrap();
        assert_eq!(local_only.len(), 2);
        let cloud_only = list_all_models(&env, &scratch.0, &["gemini".into()]).unwrap();
        assert_eq!(cloud_only.len(), 1);
        assert_eq!(cloud_only[0].id, "gemini-4");

        llama.close();
    }
}
