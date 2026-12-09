//! The ghost's workers: the background work it started (`ghost help background`), as systemd knows it. Ghost keeps
//! no job table: a worker is a running scope unit named `ghost-job-<name>-<epoch>`, its task is the unit's
//! description, and this asks systemd for them afresh (CONTRACTS.md "Background work and hooks").
use crate::env::Env;
use serde_json::{Value, json};
use std::time::Duration;

/// The unit names a worker runs under, as `systemctl` matches them.
pub const PATTERN: &str = "ghost-job-*";

#[derive(Debug, Clone, PartialEq)]
pub struct Worker {
    /// The `<name>` its unit was given.
    pub name: String,
    /// What it is doing, as its unit's description says; its name where it was given none.
    pub task: String,
    /// When it started, in seconds, from its unit's name; None where the name carries no time.
    pub since: Option<u64>,
}

impl Worker {
    pub fn json(&self) -> Value {
        json!({ "name": self.name, "task": self.task, "since": self.since })
    }
}

/// The workers running now; none where systemd cannot be asked.
pub fn running(env: &Env) -> Vec<Worker> {
    let args = ["--user", "list-units", "--type=scope", "--state=running", "--output=json", "--no-pager", PATTERN];
    match crate::process::run_command("systemctl", &args, env, Duration::from_secs(5)) {
        Ok(result) if result.code == 0 => parse(&result.stdout),
        _ => Vec::new(),
    }
}

/// `systemctl list-units --output=json`'s list, as workers, oldest first.
fn parse(listed: &str) -> Vec<Worker> {
    let Ok(Value::Array(units)) = serde_json::from_str::<Value>(listed) else { return Vec::new() };
    let mut workers: Vec<Worker> = units
        .iter()
        .filter_map(|unit| {
            let unit_name = unit["unit"].as_str()?;
            let stem = unit_name.strip_prefix("ghost-job-")?.strip_suffix(".scope")?;
            let (name, since) = match stem.rsplit_once('-') {
                Some((name, epoch)) if !name.is_empty() => match epoch.parse::<u64>() {
                    Ok(since) => (name, Some(since)),
                    Err(_) => (stem, None),
                },
                _ => (stem, None),
            };
            let described = unit["description"].as_str().map(str::trim).filter(|said| !said.is_empty() && *said != unit_name);
            Some(Worker { name: name.to_string(), task: described.unwrap_or(name).to_string(), since })
        })
        .collect();
    workers.sort_by_key(|worker| worker.since);
    workers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_is_a_running_ghost_job_unit_with_its_description_as_its_task() {
        let listed = r#"[
            {"unit":"ghost-job-reply-1765300000.scope","load":"loaded","active":"active","sub":"running","description":"Draft the reply to Imran"},
            {"unit":"ghost-job-tidy-1765200000.scope","load":"loaded","active":"active","sub":"running","description":"ghost-job-tidy-1765200000.scope"},
            {"unit":"ghost-job-odd.scope","description":""},
            {"unit":"app-foot.scope","description":"foot"}
        ]"#;
        assert_eq!(
            parse(listed),
            [
                Worker { name: "odd".into(), task: "odd".into(), since: None },
                Worker { name: "tidy".into(), task: "tidy".into(), since: Some(1765200000) },
                Worker { name: "reply".into(), task: "Draft the reply to Imran".into(), since: Some(1765300000) },
            ]
        );
        assert_eq!(parse("not json"), []);
        assert_eq!(parse("[]"), []);
    }

    #[test]
    fn no_systemctl_is_no_workers() {
        let env = Env::from([("PATH".to_string(), "/nonexistent".to_string())]);
        assert_eq!(running(&env), []);
    }
}
