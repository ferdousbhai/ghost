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

/// The daemon's current conversation, ghost summary, and status, fetched concurrently through one discovered client.
pub struct Settled {
    pub transcript: Result<Value, String>,
    pub conversation: Option<Value>,
    pub ghost: Value,
    pub status: Value,
    pub machine: Option<String>,
}

/// Where the conversation's newest page starts, when `page`, read from its oldest message, is not all of it.
fn newest_from(page: &Value) -> Option<u64> {
    let count = page["messages"].as_array().map_or(0, Vec::len) as u64;
    (page["truncated"] == true).then(|| page["total"].as_u64().unwrap_or(0).saturating_sub(count))
}

/// Fetch the newest transcript page, conversation summary, ghost summary, and daemon status in parallel.
pub async fn settle(page_size: u64) -> Settled {
    let fetch = move || {
        let client = match client() {
            Ok(client) => client,
            Err(error) => {
                return Settled { transcript: Err(error.to_string()), conversation: None, ghost: Value::Null, status: Value::Null, machine: None };
            }
        };
        let machine = client.machine().map(str::to_string);
        std::thread::scope(|scope| {
            let mut c_tx = client.clone();
            let transcript = scope.spawn(move || {
                let first = c_tx.request("GET", &format!("/api/conversation/transcript?limit={page_size}&offset=0"), None, Some(CONTROL_TIMEOUT))?;
                match newest_from(&first) {
                    Some(from) => {
                        c_tx.request("GET", &format!("/api/conversation/transcript?limit={page_size}&offset={from}"), None, Some(CONTROL_TIMEOUT))
                    }
                    None => Ok(first),
                }
            });
            let mut c_conv = client.clone();
            let conversation = scope.spawn(move || c_conv.request("GET", "/api/conversation", None, Some(CONTROL_TIMEOUT)).ok());
            let mut c_ghost = client.clone();
            let ghost = scope.spawn(move || c_ghost.request("GET", "/api/ghost", None, Some(CONTROL_TIMEOUT)).unwrap_or(Value::Null));
            let mut c_status = client;
            let status = c_status.request("GET", "/api/status", None, Some(CONTROL_TIMEOUT)).unwrap_or(Value::Null);
            Settled {
                transcript: transcript
                    .join()
                    .unwrap_or_else(|_| Err(ClientError::Protocol("The request was lost.".into())))
                    .map_err(|error| error.to_string()),
                conversation: conversation.join().ok().flatten(),
                ghost: ghost.join().unwrap_or(Value::Null),
                status,
                machine,
            }
        })
    };
    gio::spawn_blocking(fetch).await.unwrap_or_else(|_| Settled {
        transcript: Err("The request was lost.".to_string()),
        conversation: None,
        ghost: Value::Null,
        status: Value::Null,
        machine: None,
    })
}

/// Whether this machine has nothing of its own to ask: no model, and no ghost on another machine set.
pub async fn wanting() -> bool {
    gio::spawn_blocking(|| {
        let env = env::current();
        ghosts::wanting(&env, &env::home(&env))
    })
    .await
    .unwrap_or(false)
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

/// Post `body` and hand over the turn's events (CONTRACTS.md "Turn wire") one by one, or why they stopped coming.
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
        assert_eq!(newest_from(&json!({ "messages": [], "total": 0, "truncated": false })), None);
    }
}
