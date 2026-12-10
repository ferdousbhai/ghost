//! Omarchy's own model engine (`omarchy-local-ai`, `omarchy models …`), where
//! the owner has set a text model up with it (CONTRACTS.md "What answers").
//! Ghost neither names nor downloads that model, and does not wire pi to it:
//! it takes the model the owner pinned as their default, else the engine's
//! own choice, starts it when a turn needs it, asks the engine for pi's
//! overlay (`overlay pi`, the extension, provider and model that Omarchy's own
//! `omarchy agent --local-model` launches pi with), and holds the model as in
//! use while a pass runs. A model on a paired machine (`<host>/<recipe>`) is
//! that machine's to start and hold. The engine runs on none of the owner's
//! machines yet, so this is built from its documentation
//! (`/usr/share/doc/omarchy-local-ai/engine.md`) and from Omarchy's launcher,
//! and proven only on a stand-in.
use crate::abort::Abort;
use crate::env::Env;
use crate::process::{ProcessOptions, run_process};
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const MAX_ENGINE_OUTPUT_BYTES: usize = 64 * 1024;
const HOLD_RELEASE_WAIT: Duration = Duration::from_secs(2);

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
    /// Its command line.
    command: String,
    env: Env,
}

/// A text model the engine has set up.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineModel {
    /// Its recipe; `<host>/<recipe>` for one on a paired machine.
    pub recipe: String,
    pub name: String,
    /// Its context, in tokens.
    pub context: u64,
    /// Whether it is running now.
    pub active: bool,
}

/// How pi reaches a model, as the engine gives it (`overlay pi`): an extension that registers the provider, the
/// provider's id and the model's.
#[derive(Clone, Debug, PartialEq)]
pub struct Overlay {
    pub extension: String,
    pub provider: String,
    pub model: String,
}

/// A model held as in use: the engine's `stop --unless-used` leaves it running until this is dropped.
pub struct Hold(Option<Child>);

impl Drop for Hold {
    fn drop(&mut self) {
        // `hold` ends when its standard input closes; bound the wait so a hung child cannot block a turn thread forever.
        if let Some(mut child) = self.0.take() {
            drop(child.stdin.take());
            let deadline = Instant::now() + HOLD_RELEASE_WAIT;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => return,
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        }
    }
}

impl Engine {
    pub fn new(home: &Path, env: Env) -> Self {
        Self {
            status: home.join(".local/state/omarchy/agent-local/status.json"),
            network: home.join(".local/state/omarchy/agent-local/network.json"),
            pinned: home.join(".config/omarchy/defaults/local-model"),
            command: "omarchy-local-ai".to_string(),
            env,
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

    /// The text model a turn would run on: the one the owner pinned as their default, on this machine or on a
    /// paired one; else the last one started, else one that is running, else the first set up. None when the engine
    /// is not here or has no text model set up, a setup still under way included.
    pub fn model(&self) -> Option<EngineModel> {
        let pinned = std::fs::read_to_string(&self.pinned).unwrap_or_default().trim().to_string();
        // A paired machine's model is in the engine's record of the tailnet, and is that machine's to run.
        if pinned.contains('/') {
            let network = Self::record(&self.network)?;
            let model = network["models"].get(&pinned)?;
            let context = model["ctx"].as_u64()?;
            let name = model["name"].as_str().unwrap_or(&pinned).to_string();
            return Some(EngineModel { name, context, active: true, recipe: pinned });
        }
        let status = Self::record(&self.status)?;
        let models = status["models"].as_object()?;
        let usable = |recipe: &str| {
            let model = models.get(recipe)?;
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
        };
        let all = || models.keys().filter_map(|recipe| usable(recipe));
        Some(pinned.as_str())
            .filter(|pinned| !pinned.is_empty())
            .and_then(usable)
            .or_else(|| status["last"].as_str().and_then(usable))
            .or_else(|| all().find(|model| model.active))
            .or_else(|| all().next())
    }

    /// pi's way to the model, and the model held as in use, started first when it is not running; `on_loading` is
    /// told before that wait. An error is the message the turn reports.
    pub fn acquire(&self, model: &EngineModel, on_loading: Option<&dyn Fn()>, abort: &Abort) -> Result<(Overlay, Hold), String> {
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
        // The engine writes pi's overlay for a model that is running, and says where it is.
        let mut said = String::new();
        let asked = run_process(
            ProcessOptions {
                argv: &[&self.command, "overlay", "pi", &model.recipe],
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
        let lines: Vec<&str> = said.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        let overlay = match (asked.code, lines.as_slice()) {
            (Some(0), [extension, provider, id]) => {
                Overlay { extension: extension.to_string(), provider: provider.to_string(), model: id.to_string() }
            }
            _ => {
                let why = asked.spawn_error.unwrap_or_else(|| lines.last().copied().unwrap_or("it said nothing").to_string());
                return Err(format!("Omarchy's model {} gave pi no way to it: {why}", model.name));
            }
        };
        if remote {
            return Ok((overlay, Hold(None)));
        }
        // Without a hold the pass still runs; the engine may then stop the model under it, which the turn would report.
        let held = Command::new(&self.command)
            .args(["hold", &model.recipe])
            .env_clear()
            .envs(&self.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok();
        Ok((overlay, Hold(held)))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) struct Scratch(pub(crate) PathBuf);

    impl Scratch {
        pub(crate) fn new(status: Option<Value>) -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-engine-{}", crate::random::uuid()));
            std::fs::create_dir_all(dir.join(".local/state/omarchy/agent-local")).unwrap();
            std::fs::create_dir_all(dir.join(".config/omarchy/agent-local")).unwrap();
            std::fs::write(dir.join(".config/omarchy/agent-local/key"), "engine-key\n").unwrap();
            if let Some(status) = status {
                std::fs::write(dir.join(".local/state/omarchy/agent-local/status.json"), status.to_string()).unwrap();
            }
            Self(dir)
        }

        /// The stand-in for the engine's command line (`dev/stand-in-local-ai`), which records each call, whose
        /// `start` exits as told, and whose `overlay pi` wires pi to the endpoint this home's records give.
        pub(crate) fn engine(&self, start_exits: i32) -> Engine {
            use std::os::unix::fs::PermissionsExt;
            let command = self.0.join("omarchy-local-ai");
            std::fs::write(&command, include_str!("../dev/stand-in-local-ai")).unwrap();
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
        // No engine here, or nothing set up with it.
        assert_eq!(Scratch::new(None).engine(0).model(), None);
        assert_eq!(Scratch::new(Some(json!({ "models": {}, "last": null }))).engine(0).model(), None);
        assert_eq!(Scratch::new(Some(json!("not a status"))).engine(0).model(), None);

        let models = json!({
            "a-image": { "kind": "image", "name": "Pictures", "ctx": null, "endpoint": "http://127.0.0.1:11435/v1", "unit": "active" },
            "b-setting-up": { "kind": "text", "name": "Coming", "ctx": null, "endpoint": "", "unit": "installing" },
            "c-stopped": model("c-stopped", "inactive", 11436),
            "d-running": model("d-running", "active", 11437),
        });
        let last = Scratch::new(Some(json!({ "models": models, "last": "c-stopped" })));
        assert_eq!(last.engine(0).model(), Some(EngineModel { recipe: "c-stopped".into(), name: "C-STOPPED".into(), context: 65536, active: false }));
        // No last one, or one that is gone: the one that is running; with none running, the first set up.
        let running = Scratch::new(Some(json!({ "models": models, "last": "gone" })));
        assert_eq!(running.engine(0).model().map(|model| (model.recipe, model.active)), Some(("d-running".to_string(), true)));
        let stopped = Scratch::new(Some(json!({ "models": { "a-image": models["a-image"], "c-stopped": models["c-stopped"] }, "last": null })));
        assert_eq!(stopped.engine(0).model().map(|model| model.recipe), Some("c-stopped".to_string()));
        let none = Scratch::new(Some(json!({ "models": { "a-image": models["a-image"], "b-setting-up": models["b-setting-up"] }, "last": null })));
        assert_eq!(none.engine(0).model(), None);

        // The model the owner pinned as their default comes before the engine's own choice, as it does for
        // `omarchy agent`; one that is gone, or cannot answer, is passed over.
        let pin = |home: &Scratch, pinned: &str| {
            std::fs::create_dir_all(home.0.join(".config/omarchy/defaults")).unwrap();
            std::fs::write(home.0.join(".config/omarchy/defaults/local-model"), format!("{pinned}\n")).unwrap();
        };
        pin(&last, "d-running");
        assert_eq!(last.engine(0).model().map(|model| model.recipe), Some("d-running".to_string()));
        pin(&last, "a-image");
        assert_eq!(last.engine(0).model().map(|model| model.recipe), Some("c-stopped".to_string()));
        // A paired machine's model is in the engine's record of the tailnet, and is that machine's to start and hold.
        pin(&last, "spark/big");
        assert_eq!(last.engine(0).model(), None);
        std::fs::write(
            last.0.join(".local/state/omarchy/agent-local/network.json"),
            json!({ "models": { "spark/big": { "name": "Big", "ctx": 131072, "endpoint": "https://spark.tail.ts.net/local-ai/big/v1" } } })
                .to_string(),
        )
        .unwrap();
        let engine = last.engine(0);
        let far = engine.model().unwrap();
        assert_eq!(far, EngineModel { recipe: "spark/big".into(), name: "Big".into(), context: 131072, active: true });
        let (overlay, _hold) = engine.acquire(&far, None, &Abort::new()).unwrap();
        assert_eq!((overlay.provider.as_str(), overlay.model.as_str()), ("omarchy-local-spark", "big"));
        assert_eq!(last.calls(), "overlay pi spark/big\n");
    }

    #[test]
    fn a_stopped_model_is_started_and_every_model_is_held_for_as_long_as_the_pass_runs() {
        let scratch = Scratch::new(Some(json!({ "models": { "m": model("m", "inactive", 11436) }, "last": "m" })));
        let engine = scratch.engine(0);
        let stopped = engine.model().unwrap();
        let told = std::cell::Cell::new(0);
        let (overlay, hold) = engine.acquire(&stopped, Some(&|| told.set(told.get() + 1)), &Abort::new()).unwrap();
        assert_eq!(told.get(), 1);
        // pi's way to it is the engine's own: its extension, its provider and its name for the model.
        assert_eq!((overlay.provider.as_str(), overlay.model.as_str()), ("omarchy-local", "m"));
        let extension = std::fs::read_to_string(&overlay.extension).unwrap();
        assert!(extension.contains(r#"pi.registerProvider("omarchy-local""#) && extension.contains("http://127.0.0.1:11436/v1"), "{extension}");
        // Held until the pass is over.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(scratch.calls(), "start m\noverlay pi m\nhold m\n");
        drop(hold);
        assert_eq!(scratch.calls(), "start m\noverlay pi m\nhold m\nreleased\n");

        // One already running is not started again, and nobody is told to wait.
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
    fn hold_drop_terminates_a_child_that_ignores_stdin_eof() {
        let child = Command::new("/bin/sleep").arg("60").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let started = Instant::now();
        drop(Hold(Some(child)));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
