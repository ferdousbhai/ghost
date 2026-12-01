//! When each of pi's models was released, so that a short list of them can be the newest ones.
//!
//! pi lists the models of the providers it is signed in to, by name and with no dates, and neither a provider's
//! flag nor Omarchy's launcher says which are new. The public catalog pi's own lists are made from, models.dev,
//! gives each model a release date and a family (`claude-opus`, `gpt-sol`). `ghost model list --json` reads it
//! for the widget's card: fetched with `curl` at most once a week into the owner's cache, a plain request that
//! says nothing of them, and never needed: without it the order falls back to what the names say.
use crate::env::Env;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const CATALOG: &str = "https://models.dev/api.json";
/// How long a fetched catalog is used before it is fetched again.
const KEPT_MS: i64 = 7 * 24 * 3600 * 1000;

/// A model's release date (`YYYY-MM-DD`) and family, by `<provider>/<model>`.
pub type Dates = BTreeMap<String, (String, String)>;

fn cache(env: &Env, home: &Path) -> PathBuf {
    env.get("XDG_CACHE_HOME").filter(|dir| !dir.is_empty()).map_or_else(|| home.join(".cache"), PathBuf::from).join("ghost").join("model-dates.json")
}

/// The dates of the models of `providers`, from the cache while it is fresh, else fetched and cached. Empty where
/// there is no catalog to be had (no network, no `curl`, `GHOST_MODEL_DATES=off`): the list is then ordered by name.
pub fn dates(env: &Env, home: &Path, providers: &[String]) -> Dates {
    let path = cache(env, home);
    let kept = std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let fresh = |kept: &Value| crate::clock::now_ms() - kept["at"].as_i64().unwrap_or(0) < KEPT_MS;
    let covers =
        |kept: &Value| providers.iter().all(|provider| kept["providers"].as_array().is_some_and(|had| had.iter().any(|one| one == provider)));
    if let Some(kept) = kept.as_ref().filter(|kept| fresh(kept) && covers(kept)) {
        return read(&kept["models"]);
    }
    let off = env.get("GHOST_MODEL_DATES").is_some_and(|said| said == "off");
    let fetched = (!off).then(|| fetch(env)).flatten().map(|catalog| pick(&catalog, providers));
    match fetched {
        Some(models) => {
            let kept = json!({ "at": crate::clock::now_ms(), "providers": providers, "models": models });
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&path, kept.to_string());
            read(&kept["models"])
        }
        // An old catalog is better than none.
        None => kept.map(|kept| read(&kept["models"])).unwrap_or_default(),
    }
}

fn read(models: &Value) -> Dates {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    models.as_object().into_iter().flatten().map(|(id, model)| (id.clone(), (text(&model["released"]), text(&model["family"])))).collect()
}

fn fetch(env: &Env) -> Option<Value> {
    let curl = crate::env::which("curl", env)?;
    let got = std::process::Command::new(curl)
        .args(["-fsSL", "--max-time", "20", "--max-filesize", "33554432", CATALOG])
        .env_clear()
        .envs(env.iter())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    got.status.success().then(|| serde_json::from_slice(&got.stdout).ok()).flatten()
}

/// What is kept of the catalog: the release date and family of each model of `providers`.
fn pick(catalog: &Value, providers: &[String]) -> Value {
    let mut models = serde_json::Map::new();
    for provider in providers {
        for (id, model) in catalog[provider]["models"].as_object().into_iter().flatten() {
            let date = model["release_date"].as_str().filter(|date| date.len() == 10 && date.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
            if let Some(date) = date {
                let family: String = model["family"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
                    .take(64)
                    .collect();
                models.insert(format!("{provider}/{id}"), json!({ "released": date, "family": family }));
            }
        }
    }
    Value::Object(models)
}

/// A name's numbers as its version, a date at its end left out: `claude-opus-5-5` is 5.5, `gpt-6.2-sol` is 6.2.
fn version(name: &str) -> Vec<u64> {
    name.split(|c: char| !c.is_ascii_digit())
        .filter(|digits| !digits.is_empty() && digits.len() < 6)
        .filter_map(|digits| digits.parse().ok())
        .collect()
}

/// Of two names, the higher version first; of one version, the shorter name, which is the plain model and not a
/// variant of it; then by name.
fn by_name(a: &str, b: &str) -> std::cmp::Ordering {
    version(b).cmp(&version(a)).then(a.len().cmp(&b.len())).then(a.cmp(b))
}

/// One provider's models, the newest first: the plain newest model of each family, families by its release date,
/// and after those every other model by its own. A model the catalog does not know comes last, by its name.
pub fn newest_first(provider: &str, models: &[String], dates: &Dates) -> Vec<String> {
    let known = |model: &str| dates.get(&format!("{provider}/{model}")).filter(|(released, _)| !released.is_empty());
    let released = |model: &str| known(model).map(|(released, _)| released.clone());
    let mut families: BTreeMap<String, &String> = BTreeMap::new();
    for model in models {
        if let Some((_, family)) = known(model).filter(|(_, family)| !family.is_empty()) {
            let best = families.entry(family.clone()).or_insert(model);
            if by_name(model, best).is_lt() {
                *best = model;
            }
        }
    }
    let newer = |a: &&String, b: &&String| released(b).cmp(&released(a)).then(by_name(a, b));
    let mut first: Vec<&String> = families.into_values().collect();
    first.sort_by(newer);
    let mut rest: Vec<&String> = models.iter().filter(|model| !first.contains(model)).collect();
    rest.sort_by(newer);
    first.into_iter().chain(rest).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dated(models: &[(&str, &str, &str)]) -> Dates {
        models.iter().map(|(id, released, family)| (id.to_string(), (released.to_string(), family.to_string()))).collect()
    }

    fn names(models: &[&str]) -> Vec<String> {
        models.iter().map(|model| model.to_string()).collect()
    }

    #[test]
    fn the_newest_are_the_plain_newest_model_of_each_family_and_then_the_rest_by_date() {
        let dates = dated(&[
            ("openai/gpt-6.2-sol-healthcare", "2026-11-24", "gpt-sol"),
            ("openai/gpt-6.2-astra-healthcare", "2026-11-24", "gpt-astra"),
            ("openai/gpt-6.2-sol", "2026-11-17", "gpt-sol"),
            ("openai/gpt-6.2-astra", "2026-11-17", "gpt-astra"),
            ("openai/gpt-6.1-terra", "2026-10-26", "gpt-terra"),
            ("openai/gpt-6-sol", "2026-09-22", "gpt-sol"),
        ]);
        let listed = names(&[
            "chat-latest",
            "gpt-6-sol",
            "gpt-6.1-terra",
            "gpt-6.2-astra",
            "gpt-6.2-astra-healthcare",
            "gpt-6.2-sol",
            "gpt-6.2-sol-healthcare",
        ]);
        assert_eq!(
            newest_first("openai", &listed, &dates),
            // A variant released after its plain model does not come before it; one the catalog does not know is last.
            names(&[
                "gpt-6.2-sol",
                "gpt-6.2-astra",
                "gpt-6.1-terra",
                "gpt-6.2-sol-healthcare",
                "gpt-6.2-astra-healthcare",
                "gpt-6-sol",
                "chat-latest"
            ])
        );
        // With no catalog the names say it: the higher version, and of one version the plain name.
        assert_eq!(
            newest_first("anthropic", &names(&["claude-opus-4-5-20251101", "claude-opus-5", "claude-opus-5-5", "claude-opus-4-5"]), &Dates::new()),
            names(&["claude-opus-5-5", "claude-opus-5", "claude-opus-4-5", "claude-opus-4-5-20251101"])
        );
    }

    #[test]
    fn only_dates_and_families_of_the_listed_providers_are_kept_and_a_fresh_cache_is_not_fetched_again() {
        let catalog = json!({
            "anthropic": { "models": { "claude-opus-5-5": { "release_date": "2026-09-22", "family": "claude-opus", "cost": { "input": 5 } }, "odd": { "release_date": "soon" } } },
            "other": { "models": { "x": { "release_date": "2026-01-01", "family": "x" } } },
        });
        let kept = pick(&catalog, &["anthropic".to_string()]);
        assert_eq!(kept, json!({ "anthropic/claude-opus-5-5": { "released": "2026-09-22", "family": "claude-opus" } }));

        // A cache that is fresh and covers the providers asked for is all that is read: nothing is fetched.
        let dir = std::env::temp_dir().join(format!("ghost-dates-{}", crate::random::uuid()));
        std::fs::create_dir_all(dir.join("ghost")).unwrap();
        let env = Env::from([("XDG_CACHE_HOME".to_string(), dir.to_string_lossy().into_owned()), ("PATH".to_string(), "/nonexistent".to_string())]);
        let providers = ["anthropic".to_string()];
        assert!(dates(&env, &dir, &providers).is_empty());
        std::fs::write(
            dir.join("ghost/model-dates.json"),
            json!({ "at": crate::clock::now_ms(), "providers": providers, "models": kept }).to_string(),
        )
        .unwrap();
        assert_eq!(dates(&env, &dir, &providers).get("anthropic/claude-opus-5-5"), Some(&("2026-09-22".to_string(), "claude-opus".to_string())));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
