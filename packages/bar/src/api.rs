//! ghostd's HTTP API, through the client the `ghost` command uses (`ghostd::client`). The daemon is found afresh for
//! each request, so a bar that outlives a restart of ghostd or a new token goes on working, and a port, config or
//! token file that cannot be used is the error the bar shows, never another daemon's port. It is this machine's, or
//! where the owner has said their ghost is, the one on another machine. Requests block, each on a thread of its own,
//! off the GTK main loop.

use std::sync::mpsc;

use ghostd::{
    abort::Abort,
    client::{CONTROL_TIMEOUT, Client, ClientError},
    env,
    ghosts::{self, Ghost, GhostAddress, Tailnet},
};
use omui::gtk::gio;
use serde_json::Value;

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

/// The daemon's current conversation and ghost summary, fetched concurrently through one discovered client.
pub struct Settled {
    pub transcript: Result<Value, String>,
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

/// Result of settling on summon: either this machine has no model and needs the tailnet offer, or the daemon answered.
pub enum SettleResult {
    Wanting,
    Ready(Box<Settled>),
}

/// Check local/remote model availability and fetch the newest transcript page, conversation summary, and ghost summary
/// in one blocking task, avoiding sequential thread-pool hops and duplicate config reads on summon.
pub async fn settle(page_size: u64) -> SettleResult {
    let fetch = move || {
        let env = env::current();
        let home = env::home(&env);
        if ghosts::wanting(&env, &home) {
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
        let settled = std::thread::scope(|scope| {
            let mut c_tx = client.clone();
            let transcript = scope.spawn(move || {
                let first = c_tx.request("GET", &format!("/api/conversation/transcript?limit={page_size}&tail=1"), None, Some(CONTROL_TIMEOUT))?;
                match newest_from(&first) {
                    Some(from) => {
                        c_tx.request("GET", &format!("/api/conversation/transcript?limit={page_size}&offset={from}"), None, Some(CONTROL_TIMEOUT))
                    }
                    None => Ok(first),
                }
            });
            let mut c_conv = client.clone();
            let conversation = scope.spawn(move || c_conv.request("GET", "/api/conversation", None, Some(CONTROL_TIMEOUT)).ok());
            let mut c_ghost = client;
            let ghost = c_ghost.request("GET", "/api/ghost", None, Some(CONTROL_TIMEOUT)).unwrap_or(Value::Null);
            Settled {
                transcript: transcript
                    .join()
                    .unwrap_or_else(|_| Err(ClientError::Protocol("The request was lost.".into())))
                    .map_err(|error| error.to_string()),
                conversation: conversation.join().ok().flatten(),
                ghost,
                machine,
            }
        });
        SettleResult::Ready(Box::new(settled))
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

/// Lightweight background poll: fetch only `GET /api/conversation` without re-scanning models,
/// re-fetching `/api/ghost`, or pulling a 2,000-message transcript page when nothing settled.
pub async fn poll_conversation() -> Option<Value> {
    let fetch = || {
        let env = env::current();
        let home = env::home(&env);
        let mut client = Client::discover(&env, &home).ok()?;
        client.request("GET", "/api/conversation", None, Some(CONTROL_TIMEOUT)).ok()
    };
    gio::spawn_blocking(fetch).await.ok().flatten()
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
}
