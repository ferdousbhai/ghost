//! Omarchy's own model engine (`omarchy-local-ai`, `omarchy models …`), where
//! the owner has set a text model up with it.
//! Ghost neither names nor downloads that model: it takes the model the owner
//! pinned as their default (or explicitly named via `local/<recipe>`), else
//! the engine's own choice, starts it when a turn needs it, reads its
//! OpenAI-compatible endpoint and private key from the engine's files
//! (`status.json` / `network.json` and `agent-local/key` /
//! `remotes/<host>.{json,key}`), and holds the model as in use while a pass
//! runs. A model on a paired machine (`<host>/<recipe>`) is that machine's to
//! start and hold.
use crate::abort::Abort;
use crate::env::Env;
use crate::process::{ProcessOptions, run_process};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type FileStamp = (u64, u64, u64, i64, i64, i64, i64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()))
}

#[derive(Default)]
struct CachedJson {
    stamp: Option<FileStamp>,
    loaded: bool,
    value: Option<Arc<Value>>,
}

#[derive(Default)]
struct CachedText {
    stamp: Option<FileStamp>,
    loaded: bool,
    text: String,
}

#[derive(Default)]
struct EngineCache {
    status: CachedJson,
    network: CachedJson,
    pinned: CachedText,
}

const MAX_ENGINE_OUTPUT_BYTES: usize = 64 * 1024;

/// Recipe IDs in `omarchy-local-ai` are lowercase alphanumeric segments joined by single `.` or `-`.
fn is_valid_recipe_id(rid: &str) -> bool {
    !rid.is_empty() && rid.split(['.', '-']).all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// Append `chunk` while keeping the buffer within `MAX_ENGINE_OUTPUT_BYTES` (retaining the tail on overflow
/// so the final error line is always kept).
fn push_tail(out: &mut String, chunk: &str) {
    out.push_str(chunk);
    if out.len() > MAX_ENGINE_OUTPUT_BYTES {
        let mut drop_from = out.len() - MAX_ENGINE_OUTPUT_BYTES;
        while !out.is_char_boundary(drop_from) {
            drop_from += 1;
        }
        out.drain(..drop_from);
    }
}

/// The engine, as one owner's home holds it.
#[derive(Clone)]
pub struct Engine {
    /// What it records of the models set up: `status.json`.
    status: PathBuf,
    /// What it records of the models on the owner's other machines: `network.json`.
    network: PathBuf,
    /// The model the owner pinned as their default (`omarchy default agent`), a recipe or `<host>/<recipe>`.
    pinned: PathBuf,
    /// Where the engine keeps its private API key and paired-machine keys: `~/.config/omarchy/agent-local`.
    config_dir: PathBuf,
    /// Where the engine tracks active model holds (`flock(LOCK_SH)` on `<holds_dir>/<rid>`): `~/.local/state/omarchy/agent-local/holds`.
    holds_dir: PathBuf,
    /// Its command line.
    command: String,
    env: Env,
    cache: Arc<Mutex<EngineCache>>,
}

/// A text model the engine has set up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineModel {
    /// Its recipe; `<host>/<recipe>` for one on a paired machine.
    pub recipe: String,
    pub name: String,
    /// Its context, in tokens.
    pub context: u64,
    /// Whether it is running now.
    pub active: bool,
}

/// How Ghost reaches a local or paired OpenAI-compatible model endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineEndpoint {
    pub url: String,
    pub api_key: String,
    pub model_id: String,
    pub name: String,
    pub context: u64,
}

/// A model held as in use via a shared `flock(LOCK_SH)` on `~/.local/state/omarchy/agent-local/holds/<rid>`.
/// `omarchy-local-ai`'s `stop --unless-used` leaves the model running until this fd closes (on drop or process exit).
/// Never unlink the hold file on release: unlinking breaks inode identity against `LOCK_EX | LOCK_NB`.
pub struct Hold {
    _file: Option<File>,
}

impl Hold {
    pub fn none() -> Self {
        Self { _file: None }
    }

    fn acquire(holds_dir: &Path, recipe: &str) -> Self {
        if !is_valid_recipe_id(recipe) {
            return Self::none();
        }
        if std::fs::create_dir_all(holds_dir).is_err() {
            return Self::none();
        }
        // `OpenOptions::create(true).append(true)` opens with `O_CREAT | O_APPEND | O_CLOEXEC` on Unix
        // (never truncates, and child processes do not inherit the hold fd).
        let Ok(file) = OpenOptions::new().create(true).append(true).open(holds_dir.join(recipe)) else {
            return Self::none();
        };
        loop {
            // SAFETY: `file.as_raw_fd()` is an open descriptor owned by `file`.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
            if rc == 0 {
                return Self { _file: Some(file) };
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return Self::none();
            }
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(file) = &self._file {
            // Explicitly unlock so a concurrent fork() in another thread before exec() cannot linger the hold.
            // SAFETY: `file.as_raw_fd()` is an open descriptor owned by `self`.
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

impl Engine {
    pub fn new(home: &Path, env: Env) -> Self {
        Self {
            status: home.join(".local/state/omarchy/agent-local/status.json"),
            network: home.join(".local/state/omarchy/agent-local/network.json"),
            pinned: home.join(".config/omarchy/defaults/local-model"),
            config_dir: home.join(".config/omarchy/agent-local"),
            holds_dir: home.join(".local/state/omarchy/agent-local/holds"),
            command: "omarchy-local-ai".to_string(),
            env,
            cache: Arc::new(Mutex::new(EngineCache::default())),
        }
    }

    #[cfg(test)]
    pub fn with_command(mut self, command: &str) -> Self {
        self.command = command.to_string();
        self
    }

    fn record(path: &Path) -> Option<Value> {
        let mut text = String::new();
        std::fs::File::open(path).ok()?.take(4 << 20).read_to_string(&mut text).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn cached_status(&self) -> Option<Arc<Value>> {
        let stamp = file_stamp(&self.status);
        {
            let cache = self.cache.lock().unwrap();
            if cache.status.loaded && cache.status.stamp == stamp {
                return cache.status.value.clone();
            }
        }
        let value = stamp.and_then(|_| Self::record(&self.status)).map(Arc::new);
        let mut cache = self.cache.lock().unwrap();
        cache.status = CachedJson { stamp, loaded: true, value: value.clone() };
        value
    }

    fn cached_network(&self) -> Option<Arc<Value>> {
        let stamp = file_stamp(&self.network);
        {
            let cache = self.cache.lock().unwrap();
            if cache.network.loaded && cache.network.stamp == stamp {
                return cache.network.value.clone();
            }
        }
        let value = stamp.and_then(|_| Self::record(&self.network)).map(Arc::new);
        let mut cache = self.cache.lock().unwrap();
        cache.network = CachedJson { stamp, loaded: true, value: value.clone() };
        value
    }

    fn cached_pinned(&self) -> String {
        let stamp = file_stamp(&self.pinned);
        {
            let cache = self.cache.lock().unwrap();
            if cache.pinned.loaded && cache.pinned.stamp == stamp {
                return cache.pinned.text.clone();
            }
        }
        let text = stamp.and_then(|_| std::fs::read_to_string(&self.pinned).ok()).map(|s| s.trim().to_string()).unwrap_or_default();
        let mut cache = self.cache.lock().unwrap();
        cache.pinned = CachedText { stamp, loaded: true, text: text.clone() };
        text
    }

    fn read_key(path: &Path) -> Option<String> {
        let mut text = String::new();
        std::fs::File::open(path).ok()?.take(16 * 1024).read_to_string(&mut text).ok()?;
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    fn usable_local(recipe: &str, model: &Value) -> Option<EngineModel> {
        let unit = model["unit"].as_str().unwrap_or_default();
        let context = model["ctx"].as_u64()?;
        if model["kind"].as_str().unwrap_or("text") != "text" || ["installing", "removing"].contains(&unit) {
            return None;
        }
        Some(EngineModel {
            recipe: recipe.to_string(),
            name: model["name"].as_str().unwrap_or(recipe).to_string(),
            context,
            active: unit == "active",
        })
    }

    fn usable_remote(recipe: &str, model: &Value) -> Option<EngineModel> {
        let context = model["ctx"].as_u64()?;
        if model["kind"].as_str().unwrap_or("text") != "text" {
            return None;
        }
        Some(EngineModel { recipe: recipe.to_string(), name: model["name"].as_str().unwrap_or(recipe).to_string(), context, active: true })
    }

    /// Look up one specific text model by recipe (local `status.json`, or paired `<host>/<recipe>` in `network.json`).
    pub fn model_by_recipe(&self, recipe: &str) -> Option<EngineModel> {
        if recipe.contains('/') {
            let network = self.cached_network()?;
            let model = network["models"].get(recipe)?;
            return Self::usable_remote(recipe, model);
        }
        let status = self.cached_status()?;
        let model = status["models"].get(recipe)?;
        Self::usable_local(recipe, model)
    }

    /// All usable text models configured in Omarchy's local AI engine (local first, then paired tailnet models).
    pub fn models(&self) -> Vec<EngineModel> {
        let mut out = Vec::new();
        if let Some(status) = self.cached_status()
            && let Some(models) = status["models"].as_object()
        {
            for (recipe, entry) in models {
                if let Some(m) = Self::usable_local(recipe, entry) {
                    out.push(m);
                }
            }
        }
        if let Some(network) = self.cached_network()
            && let Some(models) = network["models"].as_object()
        {
            for (recipe, entry) in models {
                if recipe.contains('/')
                    && let Some(m) = Self::usable_remote(recipe, entry)
                {
                    out.push(m);
                }
            }
        }
        out
    }

    /// The text model a turn would run on: the one the owner pinned as their default, on this machine or on a
    /// paired one; else the last one started, else one that is running, else the first set up. None when the engine
    /// is not here or has no text model set up, a setup still under way included.
    pub fn model(&self) -> Option<EngineModel> {
        let pinned = self.cached_pinned();
        // A paired machine's model is in the engine's record of the tailnet, and is that machine's to run.
        if pinned.contains('/') {
            return self.model_by_recipe(&pinned);
        }
        let status = self.cached_status()?;
        let models = status["models"].as_object()?;
        let usable = |recipe: &str| models.get(recipe).and_then(|entry| Self::usable_local(recipe, entry));
        let all = || models.keys().filter_map(|recipe| usable(recipe));
        Some(pinned.as_str())
            .filter(|pinned| !pinned.is_empty())
            .and_then(usable)
            .or_else(|| status["last"].as_str().and_then(usable))
            .or_else(|| all().find(|model| model.active))
            .or_else(|| all().next())
    }

    fn endpoint(&self, model: &EngineModel) -> Result<EngineEndpoint, String> {
        if let Some((host, recipe)) = model.recipe.split_once('/') {
            let network = Self::record(&self.network).ok_or_else(|| format!("Omarchy's model {} has no network record.", model.name))?;
            let entry = network["models"].get(&model.recipe).ok_or_else(|| format!("Omarchy's model {} is not in network.json.", model.name))?;
            let url = entry["endpoint"]
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("Omarchy's model {} has no endpoint.", model.name))?
                .to_string();
            let remote_meta = Self::record(&self.config_dir.join("remotes").join(format!("{host}.json")));
            let keyless = remote_meta.as_ref().and_then(|meta| meta["keyless"].as_bool()).unwrap_or(false);
            let api_key = if keyless {
                "none".to_string()
            } else {
                Self::read_key(&self.config_dir.join("remotes").join(format!("{host}.key")))
                    .ok_or_else(|| format!("Omarchy's paired model {} has no key file for {host}.", model.name))?
            };
            return Ok(EngineEndpoint {
                url,
                api_key,
                model_id: recipe.to_string(),
                name: model.name.clone(),
                context: entry["ctx"].as_u64().unwrap_or(model.context),
            });
        }

        let status = Self::record(&self.status).ok_or_else(|| format!("Omarchy's model {} has no status record.", model.name))?;
        let entry = status["models"].get(&model.recipe).ok_or_else(|| format!("Omarchy's model {} is not in status.json.", model.name))?;
        let url = entry["endpoint"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("Omarchy's model {} has no endpoint.", model.name))?
            .to_string();
        let api_key = Self::read_key(&self.config_dir.join("key")).unwrap_or_else(|| "none".to_string());
        Ok(EngineEndpoint {
            url,
            api_key,
            model_id: model.recipe.clone(),
            name: model.name.clone(),
            context: entry["ctx"].as_u64().unwrap_or(model.context),
        })
    }

    /// The model's endpoint and API key, with the model held as in use, started first when it is not running;
    /// `on_loading` is told before that wait. An error is the message the turn reports.
    pub fn acquire(&self, model: &EngineModel, on_loading: Option<&dyn Fn()>, abort: &Abort) -> Result<(EngineEndpoint, Hold), String> {
        let remote = model.recipe.contains('/');
        if !model.active && !remote {
            if let Some(tell) = on_loading {
                tell();
            }
            let mut said = String::new();
            let exit = run_process(
                ProcessOptions {
                    argv: &[&self.command, "start", &model.recipe],
                    cwd: Path::new("/"),
                    env: &self.env,
                    abort,
                    timeout: None,
                    stdin: None,
                    merge_stderr: true,
                    tick: false,
                },
                |chunk| push_tail(&mut said, chunk),
            );
            if abort.is_aborted() {
                return Err("Turn aborted.".to_string());
            }
            if let Some(error) = exit.spawn_error {
                return Err(format!("Omarchy's model {} could not be started ({}): {error}", model.name, self.command));
            }
            if exit.code != Some(0) {
                let why = said.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("it said nothing").trim().to_string();
                return Err(format!("Omarchy's model {} did not start: {why}", model.name));
            }
        }
        let endpoint = self.endpoint(model)?;
        if remote {
            return Ok((endpoint, Hold::none()));
        }
        // Hold directly in-process via `flock(LOCK_SH)` on `~/.local/state/omarchy/agent-local/holds/<rid>`.
        // Without a hold the pass still runs; the engine may then stop the model under it, which the turn would report.
        Ok((endpoint, Hold::acquire(&self.holds_dir, &model.recipe)))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    const STAND_IN_LOCAL_AI: &str = r#"#!/bin/sh
set -u
[ -n "${STAND_IN_CALLS:-}" ] && echo "$@" >> "$STAND_IN_CALLS"
case "${1:-}" in
  start)
    exits=${STAND_IN_START_EXITS:-0}
    [ "$exits" = 0 ] || { echo 'Loading'; echo 'Error: not enough memory'; }
    exit "$exits"
    ;;
  *) exit 0 ;;
esac
"#;

    pub(crate) struct Scratch(pub(crate) PathBuf);

    impl Scratch {
        pub(crate) fn new(status: Option<Value>) -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-engine-{}", crate::random::uuid()));
            std::fs::create_dir_all(dir.join(".local/state/omarchy/agent-local")).unwrap();
            std::fs::create_dir_all(dir.join(".config/omarchy/agent-local/remotes")).unwrap();
            std::fs::write(dir.join(".config/omarchy/agent-local/key"), "engine-key\n").unwrap();
            if let Some(status) = status {
                std::fs::write(dir.join(".local/state/omarchy/agent-local/status.json"), status.to_string()).unwrap();
            }
            Self(dir)
        }

        pub(crate) fn engine(&self, start_exits: i32) -> Engine {
            use std::os::unix::fs::PermissionsExt;
            let command = self.0.join("omarchy-local-ai");
            std::fs::write(&command, STAND_IN_LOCAL_AI).unwrap();
            std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755)).unwrap();
            let env = Env::from([
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("HOME".to_string(), self.0.to_string_lossy().into_owned()),
                ("STAND_IN_CALLS".to_string(), self.0.join("calls").to_string_lossy().into_owned()),
                ("STAND_IN_START_EXITS".to_string(), start_exits.to_string()),
            ]);
            Engine::new(&self.0, env).with_command(&command.to_string_lossy())
        }

        pub(crate) fn calls(&self) -> String {
            std::fs::read_to_string(self.0.join("calls")).unwrap_or_default()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn model(name: &str, unit: &str, port: u16) -> Value {
        json!({ "recipe": name, "kind": "text", "name": name.to_uppercase(), "ctx": 65536, "port": port, "endpoint": format!("http://127.0.0.1:{port}/v1"), "unit": unit })
    }

    #[test]
    fn the_model_is_the_last_started_then_one_running_then_the_first_set_up_and_never_one_that_cannot_answer() {
        assert_eq!(Scratch::new(None).engine(0).model(), None);
        assert_eq!(Scratch::new(Some(json!({ "models": {}, "last": null }))).engine(0).model(), None);
        assert_eq!(Scratch::new(Some(json!("not a status"))).engine(0).model(), None);

        let models = json!({
            "a-image": { "kind": "image", "name": "Pictures", "ctx": null, "endpoint": "http://127.0.0.1:11435/v1", "unit": "active" },
            "b-installing": model("b-installing", "installing", 11436),
            "c-stopped": model("c-stopped", "inactive", 11437),
            "d-running": model("d-running", "active", 11438),
        });
        let last = Scratch::new(Some(json!({ "models": models, "last": "c-stopped" })));
        assert_eq!(last.engine(0).model(), Some(EngineModel { recipe: "c-stopped".into(), name: "C-STOPPED".into(), context: 65536, active: false }));
        assert_eq!(last.engine(0).models().len(), 2);
        assert_eq!(last.engine(0).model_by_recipe("d-running").map(|m| m.name), Some("D-RUNNING".to_string()));
        assert_eq!(last.engine(0).model_by_recipe("a-image"), None);

        let running = Scratch::new(Some(json!({ "models": models, "last": "a-image" })));
        assert_eq!(running.engine(0).model().map(|m| m.recipe), Some("d-running".to_string()));

        let first = Scratch::new(Some(json!({
            "models": {
                "a-image": { "kind": "image", "name": "Pictures", "ctx": null, "endpoint": "http://127.0.0.1:11435/v1", "unit": "active" },
                "c-stopped": model("c-stopped", "inactive", 11437),
            },
            "last": null,
        })));
        assert_eq!(first.engine(0).model().map(|m| m.recipe), Some("c-stopped".to_string()));

        let pin = |home: &Scratch, pinned: &str| {
            std::fs::create_dir_all(home.0.join(".config/omarchy/defaults")).unwrap();
            std::fs::write(home.0.join(".config/omarchy/defaults/local-model"), format!("{pinned}\n")).unwrap();
        };
        pin(&last, "d-running");
        assert_eq!(last.engine(0).model().map(|model| model.recipe), Some("d-running".to_string()));
        pin(&last, "a-image");
        assert_eq!(last.engine(0).model().map(|model| model.recipe), Some("c-stopped".to_string()));

        pin(&last, "spark/big");
        assert_eq!(last.engine(0).model(), None);
        std::fs::write(
            last.0.join(".local/state/omarchy/agent-local/network.json"),
            json!({ "models": { "spark/big": { "name": "Big", "ctx": 131072, "endpoint": "https://spark.tail.ts.net/local-ai/big/v1" } } })
                .to_string(),
        )
        .unwrap();
        std::fs::write(last.0.join(".config/omarchy/agent-local/remotes/spark.key"), "spark-key\n").unwrap();
        let engine = last.engine(0);
        let far = engine.model().unwrap();
        assert_eq!(far, EngineModel { recipe: "spark/big".into(), name: "Big".into(), context: 131072, active: true });
        assert_eq!(engine.models().len(), 3);
        let (endpoint, _hold) = engine.acquire(&far, None, &Abort::new()).unwrap();
        assert_eq!(
            endpoint,
            EngineEndpoint {
                url: "https://spark.tail.ts.net/local-ai/big/v1".into(),
                api_key: "spark-key".into(),
                model_id: "big".into(),
                name: "Big".into(),
                context: 131072,
            }
        );
        assert_eq!(last.calls(), "");
        std::fs::remove_file(last.0.join(".config/omarchy/agent-local/remotes/spark.key")).unwrap();
        std::fs::write(last.0.join(".config/omarchy/agent-local/remotes/spark.json"), json!({ "gateway": true, "keyless": true }).to_string())
            .unwrap();
        assert_eq!(engine.acquire(&far, None, &Abort::new()).unwrap().0.api_key, "none");
    }

    #[test]
    fn a_stopped_model_is_started_and_every_model_is_held_for_as_long_as_the_pass_runs() {
        let scratch = Scratch::new(Some(json!({ "models": { "m": model("m", "inactive", 11436) }, "last": "m" })));
        let engine = scratch.engine(0);
        let stopped = engine.model().unwrap();
        let told = std::cell::Cell::new(0);
        let (endpoint, hold) = engine.acquire(&stopped, Some(&|| told.set(told.get() + 1)), &Abort::new()).unwrap();
        assert_eq!(told.get(), 1);
        assert_eq!(
            endpoint,
            EngineEndpoint {
                url: "http://127.0.0.1:11436/v1".into(),
                api_key: "engine-key".into(),
                model_id: "m".into(),
                name: "M".into(),
                context: 65536,
            }
        );
        let hold_path = scratch.0.join(".local/state/omarchy/agent-local/holds/m");
        assert!(hold_path.is_file(), "hold file must be created under holds/<rid>");
        assert_eq!(scratch.calls(), "start m\n", "hold must be acquired in-process without spawning omarchy-local-ai hold");

        // While held, an exclusive non-blocking flock (as `stop --unless-used` uses) must fail with WouldBlock.
        let probe = OpenOptions::new().create(true).append(true).open(&hold_path).unwrap();
        // SAFETY: `probe.as_raw_fd()` is a live open descriptor owned by `probe`.
        let locked_while_held = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(locked_while_held, -1);
        assert_eq!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::WouldBlock);
        drop(probe);

        // Hold fd must carry FD_CLOEXEC so child tool processes never inherit the shared lock.
        let hold_fd = hold._file.as_ref().unwrap().as_raw_fd();
        // SAFETY: `hold_fd` is open while `hold` is live.
        let fd_flags = unsafe { libc::fcntl(hold_fd, libc::F_GETFD) };
        assert_ne!(fd_flags & libc::FD_CLOEXEC, 0, "hold fd must set FD_CLOEXEC");

        drop(hold);

        // After drop, the hold file stays on disk (preserving inode identity) and LOCK_EX succeeds immediately.
        assert!(hold_path.is_file(), "hold file must never be unlinked on release");
        let probe_after = OpenOptions::new().create(true).append(true).open(&hold_path).unwrap();
        // SAFETY: `probe_after.as_raw_fd()` is a live open descriptor owned by `probe_after`.
        let locked_after = unsafe { libc::flock(probe_after.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(locked_after, 0, "exclusive lock must succeed once Hold is dropped");
        drop(probe_after);

        let running = EngineModel { active: true, ..stopped.clone() };
        drop(engine.acquire(&running, Some(&|| told.set(told.get() + 1)), &Abort::new()).unwrap());
        assert_eq!((scratch.calls().matches("start").count(), told.get()), (1, 1));
    }

    #[test]
    fn a_model_that_does_not_start_is_the_turns_error_in_the_engines_last_words() {
        let scratch = Scratch::new(Some(json!({ "models": { "m": model("m", "inactive", 11436) }, "last": "m" })));
        let engine = scratch.engine(1);
        let model = engine.model().unwrap();
        let refused = engine.acquire(&model, None, &Abort::new()).err();
        assert_eq!(refused.as_deref(), Some("Omarchy's model M did not start: Error: not enough memory"));
        assert_eq!(scratch.calls(), "start m\n");
        let missing = Engine::new(&scratch.0, Env::new()).with_command("/nowhere/omarchy-local-ai");
        assert!(
            missing
                .acquire(&model, None, &Abort::new())
                .err()
                .unwrap()
                .starts_with("Omarchy's model M could not be started (/nowhere/omarchy-local-ai): ")
        );
    }

    #[test]
    fn invalid_recipe_ids_never_create_hold_files() {
        let scratch = Scratch::new(None);
        let holds = scratch.0.join(".local/state/omarchy/agent-local/holds");
        for bad in ["", "../escape", "a/b", ".hidden", "bad-", "UPPER", "a..b", "a--b"] {
            assert!(Hold::acquire(&holds, bad)._file.is_none(), "expected rejection for {bad:?}");
        }
        assert!(Hold::acquire(&holds, "qwen3-32b.v1")._file.is_some());
    }
}
