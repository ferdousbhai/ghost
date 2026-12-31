//! Test support: a scripted answerer for the conversation host's and HTTP API's tests.
use crate::abort::Abort;
use crate::env::Env;
use crate::turn::{Answerer, PassEvent, PassInput};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// The bound on every wait: far longer than anything in a test takes, so reaching it is a failure, never a pace.
pub(crate) const WAIT: Duration = Duration::from_secs(30);

/// What has happened so far, and a wait for what has not happened yet.
pub(crate) struct Seen<T> {
    items: Mutex<Vec<T>>,
    changed: Condvar,
}

impl<T: Clone> Seen<T> {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { items: Mutex::new(Vec::new()), changed: Condvar::new() })
    }

    /// Keep `item`; its position is returned.
    pub(crate) fn push(&self, item: T) -> usize {
        let mut items = self.items.lock().unwrap();
        items.push(item);
        self.changed.notify_all();
        items.len() - 1
    }

    pub(crate) fn all(&self) -> Vec<T> {
        self.items.lock().unwrap().clone()
    }

    /// Everything seen once `done` holds of it; a test that waits longer than `WAIT` fails.
    pub(crate) fn wait(&self, what: &str, done: impl Fn(&[T]) -> bool) -> Vec<T> {
        let items = self.items.lock().unwrap();
        let (items, timeout) = self.changed.wait_timeout_while(items, WAIT, |items| !done(items)).unwrap();
        assert!(!timeout.timed_out(), "timed out waiting for {what}");
        items.clone()
    }
}

/// Holds a scripted turn until it is released, or the turn is stopped, so
/// "the ghost is answering" is a state a test owns rather than a race it has
/// to win.
#[derive(Clone, Default)]
pub(crate) struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    pub(crate) fn release(&self) {
        *self.0.0.lock().unwrap() = true;
        self.0.1.notify_all();
    }

    pub(crate) fn hold(&self, abort: &Abort) -> Result<(), String> {
        let waker = self.clone();
        let _woken = abort.on_abort(move || {
            let _held = waker.0.0.lock().unwrap();
            waker.0.1.notify_all();
        });
        let deadline = Instant::now() + 3 * WAIT;
        let mut open = self.0.0.lock().unwrap();
        while !*open {
            if abort.is_aborted() {
                return Err("stopped".to_string());
            }
            let left = deadline.checked_duration_since(Instant::now()).ok_or("the gate was never released")?;
            open = self.0.1.wait_timeout(open, left).unwrap().0;
        }
        Ok(())
    }
}

/// One turn of the fake, in the order turns are run.
#[derive(Clone, Default)]
pub(crate) struct FakeTurn {
    pub(crate) events: Vec<PassEvent>,
    /// Fail the pass after its events, with this message.
    pub(crate) fail: Option<String>,
    /// Hold the turn before its events until released, or the turn is stopped.
    pub(crate) gate: Option<Gate>,
    /// Hold the turn after emitting `events` so in-flight `said`/`parts`/`doing` stay observable while running.
    pub(crate) after_events_gate: Option<Gate>,
    /// Put this live ACP `ask_question` elicitation to the owner mid-turn and wait for their reply.
    pub(crate) elicit: Option<crate::turn::OwnerQuestion>,
    /// Optional sink capturing the [`ElicitationReply`] returned to this pass.
    pub(crate) elicit_reply: Option<Arc<Mutex<Option<crate::turn::ElicitationReply>>>>,
    /// What a command of the turn says it showed, as an app does: a line of the file `GHOST_SOURCES` names.
    pub(crate) shows: Option<String>,
    /// Take what the owner steers while the turn is held, as the CLI harnesses do ([`crate::turn::Steer`]): after
    /// `events`, the turn takes each, then says these.
    pub(crate) takes: Option<Vec<PassEvent>>,
}

/// What a pass was given.
#[derive(Clone, Debug)]
pub(crate) struct FakeCall {
    pub(crate) prompt: String,
    pub(crate) lane: String,
    pub(crate) route: crate::turn::RoutePreference,
    pub(crate) cwd: PathBuf,
    /// The environment its commands run with.
    pub(crate) env: Env,
    pub(crate) persona: String,
}

/// Call n plays entry n of the script, or its last.
pub(crate) struct Fake {
    script: Mutex<Vec<FakeTurn>>,
    next_call: AtomicUsize,
    calls: Arc<Seen<FakeCall>>,
    /// The model the owner named (`<model>`), or None for default.
    named: Mutex<Option<String>>,
    /// The owner's runtime priority order.
    order: Mutex<Vec<crate::quota::OrderEntry>>,
    /// Whether `Local` is reported available alongside `Agy` (for testing local-vs-cloud decision routing).
    local_available: Mutex<bool>,
    /// The decision model the owner named (`<provider>/<model>`), or None for local.
    decision_named: Mutex<Option<String>>,
    /// Optional canned decision response for tests.
    decision_reply: Mutex<Option<Result<crate::decision::DecisionResponse, String>>>,
    /// Total `decide()` calls observed by this fake.
    decision_calls: AtomicUsize,
}

impl Fake {
    pub(crate) fn new(turns: Vec<FakeTurn>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(turns),
            next_call: AtomicUsize::new(0),
            calls: Seen::new(),
            named: Mutex::new(None),
            order: Mutex::new(crate::quota::default_order_entries()),
            local_available: Mutex::new(false),
            decision_named: Mutex::new(None),
            decision_reply: Mutex::new(None),
            decision_calls: AtomicUsize::new(0),
        })
    }

    pub(crate) fn set_local_available(&self, available: bool) {
        *self.local_available.lock().unwrap() = available;
    }

    pub(crate) fn set_decision_reply(&self, reply: Result<crate::decision::DecisionResponse, String>) {
        *self.decision_reply.lock().unwrap() = Some(reply);
    }

    pub(crate) fn decision_calls(&self) -> usize {
        self.decision_calls.load(Ordering::SeqCst)
    }

    /// Add a turn to the end of the script.
    pub(crate) fn then(&self, turn: FakeTurn) {
        self.script.lock().unwrap().push(turn);
    }

    pub(crate) fn calls(&self) -> Vec<FakeCall> {
        self.calls.all()
    }

    pub(crate) fn prompts(&self) -> Vec<String> {
        self.calls().into_iter().map(|call| call.prompt).collect()
    }

    /// Wait until the fake has been asked `count` times.
    pub(crate) fn wait_for_calls(&self, count: usize) {
        self.calls.wait(&format!("call {count} of the answerer"), |calls| calls.len() >= count);
    }

    /// Record a call and take its turn, held while its gate is.
    /// The call's turn, once its gate opens, with what the owner sent to it meanwhile if it takes that.
    fn enter(&self, call: FakeCall, input: &PassInput) -> Result<(FakeTurn, Vec<String>), String> {
        let n = self.next_call.fetch_add(1, Ordering::SeqCst);
        let turn = {
            let script = self.script.lock().unwrap();
            script.get(n.min(script.len().saturating_sub(1))).cloned().unwrap_or_default()
        };
        let sent = Arc::new(Mutex::new(Vec::new()));
        let taking = turn.takes.is_some().then(|| {
            let sent = sent.clone();
            input.steer.accept(move |text| {
                sent.lock().unwrap().push(text.to_string());
                true
            })
        });
        // Publish the call only after the steer acceptor is registered so `wait_for_calls` never races `steer_message`.
        self.calls.push(call);
        if let Some(gate) = &turn.gate {
            gate.hold(&input.abort)?;
        }
        drop(taking);
        let sent = std::mem::take(&mut *sent.lock().unwrap());
        Ok((turn, sent))
    }
}

impl Answerer for Fake {
    fn turn(&self, input: &PassInput, on_event: &mut dyn FnMut(PassEvent)) -> Result<(), String> {
        let call = FakeCall {
            prompt: input.prompt.clone(),
            lane: input.lane.clone(),
            route: input.route,
            cwd: input.cwd.clone(),
            env: input.env.clone(),
            persona: input.persona.clone(),
        };
        let (turn, sent) = self.enter(call, input)?;
        if let Some(question) = &turn.elicit {
            let reply = (input.elicit)(question.clone());
            if let Some(sink) = &turn.elicit_reply {
                *sink.lock().unwrap() = Some(reply);
            }
        }
        if let (Some(line), Some(file)) = (&turn.shows, input.env.get(crate::sources::VARIABLE)) {
            std::fs::write(file, line).map_err(|error| error.to_string())?;
        }
        for event in turn.events {
            on_event(event);
        }
        if let Some(gate) = &turn.after_events_gate {
            gate.hold(&input.abort)?;
        }
        for text in sent {
            on_event(PassEvent::Taken(text));
        }
        for event in turn.takes.into_iter().flatten() {
            on_event(event);
        }
        turn.fail.map_or(Ok(()), Err)
    }

    fn answering(&self) -> Option<crate::turn::Answering> {
        let chosen = self.named.lock().unwrap().clone();
        let name = chosen.clone().unwrap_or_else(|| "agy".to_string());
        Some(crate::turn::Answering { cloud: true, name: Some(name), chosen, ..Default::default() })
    }

    fn choose_model(&self, named: Option<String>) {
        *self.named.lock().unwrap() = named;
    }

    fn model_order(&self) -> Vec<crate::quota::OrderEntry> {
        self.order.lock().unwrap().clone()
    }

    fn choose_model_order(&self, order: Option<Vec<crate::quota::OrderEntry>>) {
        *self.order.lock().unwrap() = order.unwrap_or_else(crate::quota::default_order_entries);
    }

    fn runtimes(&self) -> Vec<crate::quota::RuntimeSummary> {
        let order = self.order.lock().unwrap().clone();
        let local_ready = *self.local_available.lock().unwrap();
        let mut seen = Vec::new();
        for entry in order {
            if let Some(rt) = entry.runtime_kind()
                && !seen.contains(&rt)
            {
                seen.push(rt);
            }
        }
        seen.into_iter()
            .map(|id| crate::quota::RuntimeSummary {
                id,
                available: id == crate::quota::RuntimeKind::Agy || (local_ready && id == crate::quota::RuntimeKind::Local),
                active: id == crate::quota::RuntimeKind::Agy,
                exhausted: false,
                signed_out: false,
                remaining_percent: None,
                resets_at: None,
                tier: None,
                accounts: Vec::new(),
            })
            .collect()
    }

    fn deciding(&self) -> Option<crate::turn::Answering> {
        let chosen = self.decision_named.lock().unwrap().clone();
        if let Some(spec) = chosen {
            let cloud = !spec.starts_with("llama.cpp/");
            return Some(crate::turn::Answering {
                cloud,
                name: Some(if cloud { "Gemini Decision 2".to_string() } else { spec.strip_prefix("llama.cpp/").unwrap_or(&spec).to_string() }),
                context: Some(262_144),
                chosen: Some(spec),
                ..Default::default()
            });
        }
        None
    }

    fn choose_decision(&self, named: Option<String>) {
        *self.decision_named.lock().unwrap() = named;
    }

    fn decide(&self, request: &crate::decision::DecisionRequest, _abort: &Abort) -> Result<crate::decision::DecisionResponse, String> {
        self.decision_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(reply) = self.decision_reply.lock().unwrap().clone() {
            return reply;
        }
        let Some(deciding) = self.deciding() else {
            return Err(crate::decision::NO_DECISION_MODEL.to_string());
        };
        let results = request
            .items
            .iter()
            .map(|_| {
                let mut answers = serde_json::Map::new();
                for (id, q) in &request.questions {
                    let answer = match q["type"].as_str() {
                        Some("choice") => {
                            let first = q["criteria"].as_object().and_then(|m| m.keys().next()).cloned().unwrap_or_default();
                            serde_json::json!({ "type": "choice", "choice": first, "probabilities": { first: 1.0 }, "confidence": 1.0 })
                        }
                        Some("score") => serde_json::json!({ "type": "score", "score": 0.0, "confidence": 1.0 }),
                        _ => serde_json::json!({ "type": "bool", "probability": 0.9 }),
                    };
                    answers.insert(id.clone(), answer);
                }
                serde_json::json!({ "ok": true, "answers": answers })
            })
            .collect();
        Ok(crate::decision::DecisionResponse {
            model: deciding.chosen.unwrap_or_else(|| "local".to_string()),
            cloud: deciding.cloud,
            results,
            usage: crate::turn::Usage { input: 100 * request.items.len() as u64, output: 0, cache_read: 0, cache_write: 0, cost: 0.00001 },
        })
    }
}

pub(crate) fn said(block: &str, delta: &str) -> PassEvent {
    PassEvent::Text { block: block.to_string(), delta: delta.to_string() }
}

/// A turn that says `text`.
pub(crate) fn says(text: &str) -> FakeTurn {
    FakeTurn { events: vec![said("a", text)], ..Default::default() }
}

/// Turns for the common case: each string is one reply.
pub(crate) fn replies(texts: &[&str]) -> Vec<FakeTurn> {
    texts.iter().map(|text| says(text)).collect()
}
