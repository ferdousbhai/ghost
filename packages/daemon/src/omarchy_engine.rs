//! Omarchy's own model engine (`omarchy-local-ai`, `omarchy models …`), where
//! the owner has set a text model up with it (CONTRACTS.md "What answers").
//! Ghost neither names nor downloads that model: it reads the engine's own
//! record of what is set up, starts the model when a turn needs it, and holds
//! it as in use while a pass runs. The engine runs on none of the owner's
//! machines yet, so this is built from its documentation
//! (`/usr/share/doc/omarchy-local-ai/engine.md`) and proven only on a stand-in.
use crate::abort::Abort;
use crate::env::Env;
use crate::process::{ProcessOptions, run_process};
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// The engine, as one owner's home holds it.
#[derive(Clone)]
pub struct Engine {
    /// What it records of the models set up: `status.json`.
    status: PathBuf,
    /// The key its models' servers ask for.
    key: PathBuf,
    /// Its command line.
    command: String,
    env: Env,
}

/// A text model the engine has set up.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineModel {
    pub recipe: String,
    pub name: String,
    /// Its context, in tokens.
    pub context: u64,
    /// Its OpenAI-compatible endpoint, `/v1` included.
    pub endpoint: String,
    /// Whether it is running now.
    pub active: bool,
}

/// A model held as in use: the engine's `stop --unless-used` leaves it running until this is dropped.
pub struct Hold(Option<Child>);

impl Drop for Hold {
    fn drop(&mut self) {
        // `hold` ends when its standard input closes.
        if let Some(mut child) = self.0.take() {
            drop(child.stdin.take());
            let _ = child.wait();
        }
    }
}

impl Engine {
    pub fn new(home: &Path, env: Env) -> Self {
        Self {
            status: home.join(".local/state/omarchy/agent-local/status.json"),
            key: home.join(".config/omarchy/agent-local/key"),
            command: "omarchy-local-ai".to_string(),
            env,
        }
    }

    #[cfg(test)]
    pub fn with_command(mut self, command: &str) -> Self {
        self.command = command.to_string();
        self
    }

    /// The text model a turn would run on: the last one started, else one that is running, else the first set up.
    /// None when the engine is not here or has no text model set up, a setup still under way included.
    pub fn model(&self) -> Option<EngineModel> {
        let mut text = String::new();
        std::fs::File::open(&self.status).ok()?.take(4 << 20).read_to_string(&mut text).ok()?;
        let status: Value = serde_json::from_str(&text).ok()?;
        let models = status["models"].as_object()?;
        let usable = |recipe: &str| {
            let model = models.get(recipe)?;
            let unit = model["unit"].as_str().unwrap_or_default();
            let (context, endpoint) = (model["ctx"].as_u64()?, model["endpoint"].as_str().filter(|endpoint| !endpoint.is_empty())?);
            if model["kind"].as_str().unwrap_or("text") != "text" || ["installing", "removing"].contains(&unit) {
                return None;
            }
            Some(EngineModel {
                recipe: recipe.to_string(),
                name: model["name"].as_str().unwrap_or(recipe).to_string(),
                context,
                endpoint: endpoint.to_string(),
                active: unit == "active",
            })
        };
        let all = || models.keys().filter_map(|recipe| usable(recipe));
        status["last"].as_str().and_then(usable).or_else(|| all().find(|model| model.active)).or_else(|| all().next())
    }

    /// The model's key, and the model held as in use, started first when it is not running; `on_loading` is told
    /// before that wait. An error is the message the turn reports.
    pub fn acquire(&self, model: &EngineModel, on_loading: Option<&dyn Fn()>, abort: &Abort) -> Result<(String, Hold), String> {
        if !model.active {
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
                |chunk| said.push_str(chunk),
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
        let key =
            std::fs::read_to_string(&self.key).map_err(|error| format!("Omarchy's model key could not be read ({}): {error}", self.key.display()))?;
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
        Ok((key.trim().to_string(), Hold(held)))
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

        /// A stand-in for the engine's command line, which records each call and whose `start` exits as told.
        pub(crate) fn engine(&self, start_exits: i32) -> Engine {
            use std::os::unix::fs::PermissionsExt;
            let command = self.0.join("omarchy-local-ai");
            let script = format!(
                "#!/bin/sh\necho \"$@\" >> '{calls}'\ncase \"$1\" in\n  start) echo 'Loading'; echo 'Error: not enough memory'; exit {start_exits};;\n  hold) cat > /dev/null; echo released >> '{calls}';;\nesac\n",
                calls = self.0.join("calls").display()
            );
            std::fs::write(&command, script).unwrap();
            std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755)).unwrap();
            let env = Env::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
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
        assert_eq!(
            last.engine(0).model(),
            Some(EngineModel {
                recipe: "c-stopped".into(),
                name: "C-STOPPED".into(),
                context: 65536,
                endpoint: "http://127.0.0.1:11436/v1".into(),
                active: false
            })
        );
        // No last one, or one that is gone: the one that is running; with none running, the first set up.
        let running = Scratch::new(Some(json!({ "models": models, "last": "gone" })));
        assert_eq!(running.engine(0).model().map(|model| (model.recipe, model.active)), Some(("d-running".to_string(), true)));
        let stopped = Scratch::new(Some(json!({ "models": { "a-image": models["a-image"], "c-stopped": models["c-stopped"] }, "last": null })));
        assert_eq!(stopped.engine(0).model().map(|model| model.recipe), Some("c-stopped".to_string()));
        let none = Scratch::new(Some(json!({ "models": { "a-image": models["a-image"], "b-setting-up": models["b-setting-up"] }, "last": null })));
        assert_eq!(none.engine(0).model(), None);
    }

    #[test]
    fn a_stopped_model_is_started_and_every_model_is_held_for_as_long_as_the_pass_runs() {
        let scratch = Scratch::new(Some(json!({ "models": { "m": model("m", "inactive", 11436) }, "last": "m" })));
        let engine = scratch.engine(0);
        let stopped = engine.model().unwrap();
        let told = std::cell::Cell::new(0);
        let (key, hold) = engine.acquire(&stopped, Some(&|| told.set(told.get() + 1)), &Abort::new()).unwrap();
        assert_eq!((key.as_str(), told.get()), ("engine-key", 1));
        // Held until the pass is over.
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(scratch.calls(), "start m\nhold m\n");
        drop(hold);
        assert_eq!(scratch.calls(), "start m\nhold m\nreleased\n");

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
}
