//! ghostd's HTTP API, through the client the `ghost` command uses (`ghostd::client`). The daemon is found afresh for
//! each request, so a bar that outlives a restart of ghostd or a new token goes on working, and a port, config or
//! token file that cannot be used is the error the bar shows, never another daemon's port. It is this machine's, or
//! where the owner has said their ghost is, the one on another machine. Requests block, each on a thread of its own,
//! off the GTK main loop.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use ghostd::{
    abort::Abort,
    client::{CONTROL_TIMEOUT, Client, ClientError},
    env,
    ghosts::{self, Ghost, GhostAddress, Tailnet},
};
use omui::gtk::{gio, glib};
use serde_json::{Value, json};

const EVENTS_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const EVENTS_MAX_BACKOFF: Duration = Duration::from_secs(5);

fn client() -> Result<Client, ClientError> {
    let env = env::current();
    Client::discover(&env, &env::home(&env))
}

/// The name of the machine the ghost is on when it is not this one; none too while the config cannot be read, which
/// the first request says.
pub fn machine() -> Option<String> {
    let env = env::current();
    ghosts::remote_machine(&env, &env::home(&env))
}

fn next_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(EVENTS_MAX_BACKOFF)
}

/// Cached newest transcript window kept in memory by `ghost-bar` so SSE invalidations and
/// re-summons fetch only incremental deltas (`offset=loaded_end`) instead of 2,000 messages.
#[derive(Clone, Debug, Default)]
pub struct TranscriptCache {
    pub machine: Option<String>,
    pub offset: u64,
    pub total: u64,
    pub messages: Vec<Value>,
    pub read_through: Option<String>,
}

impl TranscriptCache {
    pub fn loaded_end(&self) -> u64 {
        self.offset.saturating_add(self.messages.len() as u64)
    }

    /// Replace the cached window from a full/tail `/api/conversation/transcript` response.
    pub fn replace_from_full(&mut self, machine: Option<String>, page: &Value) {
        let msgs = page["messages"].as_array().cloned().unwrap_or_default();
        let total = page["total"].as_u64().unwrap_or(msgs.len() as u64);
        let offset = page["offset"].as_u64().unwrap_or_else(|| total.saturating_sub(msgs.len() as u64));
        self.machine = machine;
        self.offset = offset;
        self.total = total;
        self.messages = msgs;
        self.read_through = page["readThrough"].as_str().map(str::to_string);
    }

    /// Append an incremental delta fetched from `loaded_end`, trimming the front to stay within `page_size`.
    pub fn apply_delta(&mut self, delta: &Value, page_size: u64) -> bool {
        let Some(new_msgs) = delta["messages"].as_array() else { return false };
        let Some(delta_total) = delta["total"].as_u64() else { return false };
        if self.loaded_end().saturating_add(new_msgs.len() as u64) != delta_total {
            return false;
        }
        self.messages.extend(new_msgs.iter().cloned());
        let cap = usize::try_from(page_size).unwrap_or(usize::MAX).max(1);
        if self.messages.len() > cap {
            let drop_count = self.messages.len() - cap;
            self.messages.drain(..drop_count);
            self.offset = self.offset.saturating_add(drop_count as u64);
        }
        self.total = delta_total;
        if let Some(rt) = delta["readThrough"].as_str() {
            self.read_through = Some(rt.to_string());
        }
        true
    }

    /// Reconstruct the wire-compatible transcript JSON object consumed by `exchanges_of()`.
    pub fn to_transcript_json(&self) -> Value {
        let mut obj = json!({
            "messages": self.messages,
            "total": self.total,
            "offset": self.offset,
            "truncated": (self.messages.len() as u64) < self.total,
        });
        if let Some(rt) = &self.read_through {
            obj["readThrough"] = json!(rt);
        }
        obj
    }
}

/// How the transcript changed on this `settle()` pass.
pub enum TranscriptUpdate {
    /// `messageCount` matches our cached `loaded_end` on the same machine (zero transcript round-trip).
    Unchanged,
    /// Incremental slice fetched from `offset=loaded_end`.
    Delta(Value),
    /// Full/tail page fetched from scratch (first summon, conversation reset, machine switch, or large gap).
    Full(Value),
}

/// The daemon's current conversation and ghost summary, fetched concurrently through one discovered client.
pub struct Settled {
    pub transcript: Result<TranscriptUpdate, String>,
    pub conversation: Option<Value>,
    pub ghost: Value,
    pub machine: Option<String>,
}

/// Where the conversation's newest page starts, when `page` came from an older daemon that ignored `tail=1`.
fn newest_from(page: &Value) -> Option<u64> {
    if page["offset"].is_u64() {
        return None;
    }
    let count = page["messages"].as_array().map_or(0, Vec::len) as u64;
    (page["truncated"] == true).then(|| page["total"].as_u64().unwrap_or(0).saturating_sub(count))
}

fn fetch_tail_transcript(client: &mut Client, page_size: u64) -> Result<Value, ClientError> {
    let first = client.request("GET", &format!("/api/conversation/transcript?limit={page_size}&tail=1"), None, Some(CONTROL_TIMEOUT))?;
    match newest_from(&first) {
        Some(from) => {
            let mut page =
                client.request("GET", &format!("/api/conversation/transcript?limit={page_size}&offset={from}"), None, Some(CONTROL_TIMEOUT))?;
            if let Some(obj) = page.as_object_mut() {
                obj.entry("offset").or_insert_with(|| json!(from));
            }
            Ok(page)
        }
        None => Ok(first),
    }
}

fn fetch_incremental_transcript(
    client: &mut Client,
    page_size: u64,
    machine: &Option<String>,
    cached: Option<&(Option<String>, u64)>,
    conversation: Option<&Value>,
) -> Result<TranscriptUpdate, ClientError> {
    if let (Some((cached_machine, loaded_end)), Some(conv)) = (cached, conversation)
        && cached_machine == machine
        && let Some(msg_count) = conv["messageCount"].as_u64()
    {
        if msg_count == *loaded_end {
            return Ok(TranscriptUpdate::Unchanged);
        }
        if msg_count > *loaded_end && msg_count - *loaded_end <= page_size {
            let delta =
                client.request("GET", &format!("/api/conversation/transcript?limit={page_size}&offset={loaded_end}"), None, Some(CONTROL_TIMEOUT))?;
            let delta_len = delta["messages"].as_array().map_or(0, Vec::len) as u64;
            let delta_total = delta["total"].as_u64();
            if delta_total == Some(loaded_end.saturating_add(delta_len)) {
                return Ok(TranscriptUpdate::Delta(delta));
            }
        }
    }
    fetch_tail_transcript(client, page_size).map(TranscriptUpdate::Full)
}

/// Result of settling on summon: either this machine has no model and needs the tailnet offer, or the daemon answered.
pub enum SettleResult {
    Wanting,
    Ready(Box<Settled>),
}

/// Check local/remote model availability and fetch conversation summary, ghost summary, and only the
/// incremental transcript delta from `cached` (`(machine, loaded_end)`), avoiding redundant 2,000-message
/// downloads and duplicate config reads.
pub async fn settle(page_size: u64, cached: Option<(Option<String>, u64)>) -> SettleResult {
    let fetch = move || {
        let env = env::current();
        let home = env::home(&env);
        if cached.is_none() && ghosts::wanting(&env, &home) {
            return SettleResult::Wanting;
        }
        let client = match Client::discover(&env, &home) {
            Ok(client) => client,
            Err(error) => {
                return SettleResult::Ready(Box::new(Settled {
                    transcript: Err(error.to_string()),
                    conversation: None,
                    ghost: Value::Null,
                    machine: None,
                }));
            }
        };
        let machine = client.machine().map(str::to_string);
        let (conversation, ghost, mut c_tx) = std::thread::scope(|scope| {
            let mut c_conv = client.clone();
            let conv = scope.spawn(move || c_conv.request("GET", "/api/conversation", None, Some(CONTROL_TIMEOUT)).ok());
            let mut c_ghost = client.clone();
            let ghost = c_ghost.request("GET", "/api/ghost", None, Some(CONTROL_TIMEOUT)).unwrap_or(Value::Null);
            (conv.join().ok().flatten(), ghost, client)
        });
        let transcript =
            fetch_incremental_transcript(&mut c_tx, page_size, &machine, cached.as_ref(), conversation.as_ref()).map_err(|e| e.to_string());
        SettleResult::Ready(Box::new(Settled { transcript, conversation, ghost, machine }))
    };
    gio::spawn_blocking(fetch).await.unwrap_or_else(|_| {
        SettleResult::Ready(Box::new(Settled {
            transcript: Err("The request was lost.".to_string()),
            conversation: None,
            ghost: Value::Null,
            machine: None,
        }))
    })
}

/// Invalidation signal delivered by the persistent `GET /api/events` SSE subscriber.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventsSignal {
    Updated,
    Reconnected,
}

type EventHandler = Rc<dyn Fn(EventsSignal)>;

thread_local! {
    static EVENT_HANDLERS: RefCell<HashMap<u64, EventHandler>> = RefCell::new(HashMap::new());
}
static NEXT_EVENT_SUB_ID: AtomicU64 = AtomicU64::new(1);

/// Active background `GET /api/events` SSE subscription; dropping it aborts the stream and removes its handler.
pub struct EventsSubscription {
    id: u64,
    abort: Abort,
}

impl Drop for EventsSubscription {
    fn drop(&mut self) {
        self.abort.abort();
        EVENT_HANDLERS.with(|handlers| {
            handlers.borrow_mut().remove(&self.id);
        });
    }
}

/// Classify one SSE JSON frame from `GET /api/events`: ignore keepalive pings so `ghost-bar`
/// does not trigger redundant transcript reloads every 15 s.
fn event_signal(event: &Value) -> Option<EventsSignal> {
    if event.get("type").and_then(Value::as_str) == Some("ping") { None } else { Some(EventsSignal::Updated) }
}

/// Subscribe to `ghostd`'s `GET /api/events` SSE stream on a background thread with exponential reconnect
/// backoff (`250ms`..`5s`), dispatching signals directly onto the GTK main context with zero polling timers.
pub fn subscribe_events(on_signal: impl Fn(EventsSignal) + 'static) -> EventsSubscription {
    let id = NEXT_EVENT_SUB_ID.fetch_add(1, Ordering::Relaxed);
    EVENT_HANDLERS.with(|handlers| {
        handlers.borrow_mut().insert(id, Rc::new(on_signal));
    });
    let abort = Abort::new();
    let stop = abort.clone();
    std::thread::spawn(move || {
        let dispatch = |signal: EventsSignal| {
            glib::MainContext::default().invoke(move || {
                let handler = EVENT_HANDLERS.with(|handlers| handlers.borrow().get(&id).cloned());
                if let Some(cb) = handler {
                    cb(signal);
                }
            });
        };
        let mut backoff = EVENTS_INITIAL_BACKOFF;
        let mut had_connection = false;
        while !stop.is_aborted() {
            let env = env::current();
            let home = env::home(&env);
            if let Ok(mut client) = Client::discover(&env, &home) {
                let mut opened_once = false;
                let _ = client.stream_with_open(
                    "/api/events",
                    None,
                    Some(&stop),
                    &mut || {
                        opened_once = true;
                        backoff = EVENTS_INITIAL_BACKOFF;
                        if had_connection {
                            dispatch(EventsSignal::Reconnected);
                        }
                        had_connection = true;
                    },
                    &mut |event| {
                        if let Some(signal) = event_signal(event) {
                            dispatch(signal);
                        }
                    },
                );
                if opened_once {
                    backoff = EVENTS_INITIAL_BACKOFF;
                }
            }
            if stop.is_aborted() {
                break;
            }
            stop.wait(backoff);
            backoff = next_backoff(backoff);
        }
    });
    EventsSubscription { id, abort }
}

/// The ghosts on the owner's other machines, asked for now, or why they cannot be looked for.
pub async fn others() -> Result<Vec<Ghost>, Tailnet> {
    let find = || {
        let env = env::current();
        ghosts::others(&env, &env::home(&env), &ghosts::tailscale_runner(env.clone()))
    };
    gio::spawn_blocking(find).await.unwrap_or(Ok(Vec::new()))
}

/// Say the ghost at `address` answers here, as `ghost use` does: it is asked, and saved once it has answered.
pub async fn use_ghost(address: GhostAddress) -> Result<(), String> {
    let save = move || {
        let env = env::current();
        ghosts::use_ghost(&env, &env::home(&env), Some(&address))
    };
    match gio::spawn_blocking(save).await {
        Ok(saved) => saved.map(drop).map_err(|refusal| refusal.message().to_string()),
        Err(_) => Err("The request was lost.".to_string()),
    }
}

/// One JSON request, which the daemon answers at once.
pub async fn call(method: &'static str, path: String, body: Option<Value>) -> Result<Value, String> {
    let request = move || client()?.request(method, &path, body.as_ref(), Some(CONTROL_TIMEOUT));
    match gio::spawn_blocking(request).await {
        Ok(answer) => answer.map_err(|error| error.to_string()),
        Err(_) => Err("The request was lost.".to_string()),
    }
}

/// Fetch the newest renderable transcript messages for one specific open lane (when it aged past the global tail).
pub async fn fetch_lane_transcript(lane: String, limit: u64) -> Result<Value, String> {
    let path = format!("/api/conversation/transcript?lane={lane}&view=messages&tail=1&limit={limit}");
    call("GET", path, None).await
}

/// Upload an image attachment (PNG/JPEG/GIF/WebP) to the daemon, returning `"attachments/<file>"`.
pub async fn upload_attachment(content_type: String, bytes: Vec<u8>) -> Result<String, String> {
    let upload = move || {
        let resp = client()?.upload("/api/conversation/attachments", &content_type, &bytes, Some(CONTROL_TIMEOUT))?;
        resp["path"].as_str().map(str::to_string).ok_or_else(|| ClientError::Protocol("Attachment upload returned no path.".into()))
    };
    match gio::spawn_blocking(upload).await {
        Ok(answer) => answer.map_err(|error| error.to_string()),
        Err(_) => Err("The upload was lost.".to_string()),
    }
}

/// Post `body` and hand over the turn's SSE events one by one, or why they stopped coming.
/// The channel closes when the daemon ends the stream, or when `abort` is aborted, which ends the reading alone:
/// the turn is stopped through the API.
pub fn stream(path: &'static str, body: Value, abort: Abort) -> mpsc::Receiver<Result<Value, String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let stop = abort.clone();
        let read = client().and_then(|mut client| {
            client.stream(path, Some(&body), Some(&abort), &mut |event| {
                if tx.send(Ok(event.clone())).is_err() {
                    stop.abort();
                }
            })
        });
        if let Err(error) = read {
            let _ = tx.send(Err(error.to_string()));
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_conversation_longer_than_a_page_is_read_from_its_newest_page() {
        assert_eq!(newest_from(&json!({ "messages": [1, 2], "total": 2, "truncated": false })), None);
        assert_eq!(newest_from(&json!({ "messages": [1, 2], "total": 5, "truncated": true })), Some(3));
        assert_eq!(newest_from(&json!({ "messages": [4, 5], "total": 5, "truncated": true, "offset": 3 })), None);
        assert_eq!(newest_from(&json!({ "messages": [], "total": 0, "truncated": false })), None);
    }

    #[test]
    fn transcript_cache_merges_incremental_deltas_and_trims_to_page_size() {
        let mut cache = TranscriptCache::default();
        cache.replace_from_full(
            None,
            &json!({ "messages": [{ "entryId": "e1" }, { "entryId": "e2" }], "total": 2, "offset": 0, "readThrough": "2026-12-18T00:00:00Z" }),
        );
        assert_eq!(cache.loaded_end(), 2);

        // Delta appends cleanly and advances `loaded_end` and `readThrough`.
        assert!(cache.apply_delta(&json!({ "messages": [{ "entryId": "e3" }], "total": 3, "readThrough": "2026-12-18T00:01:00Z" }), 3,));
        assert_eq!((cache.offset, cache.total, cache.loaded_end()), (0, 3, 3));
        assert_eq!(cache.read_through.as_deref(), Some("2026-12-18T00:01:00Z"));

        // Delta exceeding page_size trims oldest messages and advances `offset` so `loaded_end == total`.
        assert!(cache.apply_delta(&json!({ "messages": [{ "entryId": "e4" }, { "entryId": "e5" }], "total": 5 }), 3));
        assert_eq!((cache.offset, cache.total, cache.loaded_end()), (2, 5, 5));
        assert_eq!(cache.messages.len(), 3);
        assert_eq!(cache.messages[0]["entryId"], "e3");
        assert_eq!(cache.messages[2]["entryId"], "e5");

        // Mismatched total (e.g. concurrent reset) is rejected cleanly so caller falls back to full fetch.
        assert!(!cache.apply_delta(&json!({ "messages": [{ "entryId": "e1" }], "total": 1 }), 3));
    }

    #[test]
    fn keepalive_ping_events_are_ignored_on_events_sse_stream() {
        assert_eq!(event_signal(&json!({ "type": "ping" })), None);
        assert_eq!(event_signal(&json!({ "type": "changed", "rev": 3 })), Some(EventsSignal::Updated));
        assert_eq!(event_signal(&json!({ "type": "conversation" })), Some(EventsSignal::Updated));
        assert_eq!(event_signal(&json!({})), Some(EventsSignal::Updated));

        // End-to-end wire test against `event: ping\ndata: {"type":"ping"}\n\n` + real invalidation event.
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ghost-bar-ping-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let token_path = dir.join("api-token");
        let config_path = dir.join("config.json");
        std::fs::write(&token_path, format!("{}\n", "b".repeat(64))).unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let server = ghostd::http::Server::start("127.0.0.1:0".parse().unwrap(), |_req, res| {
            let mut stream = res.event_stream().unwrap();
            stream.write("event: ping\ndata: {\"type\":\"ping\"}\n\n").unwrap();
            stream.write("id: 7\ndata: {\"type\":\"changed\",\"rev\":7}\n\n").unwrap();
            stream.write("event: ping\ndata: {\"type\":\"ping\"}\n\n").unwrap();
        })
        .unwrap();
        let port = server.local_port();
        std::fs::write(&config_path, json!({ "port": port }).to_string()).unwrap();
        let env = env::Env::from([
            ("GHOSTD_CONFIG".into(), config_path.display().to_string()),
            ("GHOSTD_API_TOKEN_FILE".into(), token_path.display().to_string()),
        ]);
        let mut client = Client::discover(&env, &dir).unwrap();
        let mut delivered = Vec::new();
        client
            .stream_with_open("/api/events", None, None, &mut || {}, &mut |event| {
                if let Some(signal) = event_signal(event) {
                    delivered.push(signal);
                }
            })
            .unwrap();
        assert_eq!(delivered, vec![EventsSignal::Updated]);
        server.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn events_backoff_doubles_and_caps_at_five_seconds() {
        let mut d = EVENTS_INITIAL_BACKOFF;
        assert_eq!(d, Duration::from_millis(250));
        d = next_backoff(d);
        assert_eq!(d, Duration::from_millis(500));
        d = next_backoff(d);
        assert_eq!(d, Duration::from_secs(1));
        d = next_backoff(d);
        assert_eq!(d, Duration::from_secs(2));
        d = next_backoff(d);
        assert_eq!(d, Duration::from_secs(4));
        d = next_backoff(d);
        assert_eq!(d, Duration::from_secs(5));
        assert_eq!(next_backoff(d), Duration::from_secs(5));
    }

    #[test]
    fn incremental_transcript_skips_unchanged_fetches_delta_from_loaded_end_and_recovers_on_reset() {
        use std::sync::{Arc, Mutex};

        let dir = std::env::temp_dir().join(format!("ghost-bar-inc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let token_path = dir.join("api-token");
        let config_path = dir.join("config.json");
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&token_path, format!("{}\n", "a".repeat(64))).unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let seen_targets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let total = Arc::new(std::sync::atomic::AtomicU64::new(3));
        let seen_srv = seen_targets.clone();
        let total_srv = total.clone();
        let server = ghostd::http::Server::start("127.0.0.1:0".parse().unwrap(), move |req, res| {
            let mut full_target = req.path.clone();
            let mut params = Vec::new();
            for key in ["limit", "offset", "tail"] {
                if let Some(v) = req.query(key) {
                    params.push(format!("{key}={v}"));
                }
            }
            if !params.is_empty() {
                full_target.push('?');
                full_target.push_str(&params.join("&"));
            }
            seen_srv.lock().unwrap().push(full_target);
            let n = total_srv.load(Ordering::SeqCst);
            let offset = req.query("offset").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            let msgs: Vec<Value> = (offset..n).map(|i| json!({ "entryId": format!("e{i}") })).collect();
            res.json(200, &json!({ "messages": msgs, "total": n, "offset": offset, "truncated": offset > 0 }));
        })
        .unwrap();
        let port = server.local_port();
        std::fs::write(&config_path, json!({ "port": port }).to_string()).unwrap();
        let env = env::Env::from([
            ("GHOSTD_CONFIG".into(), config_path.display().to_string()),
            ("GHOSTD_API_TOKEN_FILE".into(), token_path.display().to_string()),
        ]);
        let mut c = Client::discover(&env, &dir).unwrap();

        // 1. Cold fetch uses `tail=1`.
        let first = fetch_incremental_transcript(&mut c, 10, &None, None, Some(&json!({ "messageCount": 3 }))).unwrap();
        let mut cache = TranscriptCache::default();
        let TranscriptUpdate::Full(page) = first else { panic!("expected full fetch") };
        cache.replace_from_full(None, &page);
        assert_eq!(cache.loaded_end(), 3);

        // 2. Same `messageCount == loaded_end` makes ZERO transcript HTTP requests.
        let before_reqs = seen_targets.lock().unwrap().len();
        let second = fetch_incremental_transcript(&mut c, 10, &None, Some(&(None, cache.loaded_end())), Some(&json!({ "messageCount": 3 }))).unwrap();
        assert!(matches!(second, TranscriptUpdate::Unchanged));
        assert_eq!(seen_targets.lock().unwrap().len(), before_reqs);

        // 3. New message arrives -> fetches ONLY `offset=3` delta!
        total.store(4, Ordering::SeqCst);
        let third = fetch_incremental_transcript(&mut c, 10, &None, Some(&(None, cache.loaded_end())), Some(&json!({ "messageCount": 4 }))).unwrap();
        let TranscriptUpdate::Delta(delta) = third else { panic!("expected delta fetch") };
        assert!(cache.apply_delta(&delta, 10));
        assert_eq!(cache.loaded_end(), 4);
        assert_eq!(seen_targets.lock().unwrap().last().map(String::as_str), Some("/api/conversation/transcript?limit=10&offset=3"));

        // 4. Reset (`messageCount < loaded_end`) falls back to `tail=1` full fetch.
        total.store(1, Ordering::SeqCst);
        let fourth = fetch_incremental_transcript(&mut c, 10, &None, Some(&(None, cache.loaded_end())), Some(&json!({ "messageCount": 1 }))).unwrap();
        assert!(matches!(fourth, TranscriptUpdate::Full(_)));
        assert_eq!(seen_targets.lock().unwrap().last().map(String::as_str), Some("/api/conversation/transcript?limit=10&tail=1"));

        server.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
