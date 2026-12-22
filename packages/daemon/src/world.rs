//! Symbolic world model (`ghost world`): a compact, local-only cheat-sheet of
//! this machine's environment (`world/map.json`, mode `0600`, max 64 KiB) and
//! compiled executable skills (`world/skills/<slug>`, mode `0700`, stdlib scripts).
//!
//! Lives under `$XDG_DATA_HOME/ghost/world/` (preserved across `ghost new --yes`
//! conversation resets) with zero background daemons and zero prompt bloat.
use crate::abort::Abort;
use crate::env::{Env, which};
use crate::home::WORLD_DIRNAME;
use crate::private_file::{ensure_private_dir, read_text, write_json_atomic};
use crate::process::{ProcessOptions, run_command, run_process};
use crate::trash::trash_path;
use crate::xdg::{Base, base_dir, expand_home};
use serde_json::{Value, json};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MAP_FILENAME: &str = "map.json";
pub const SKILLS_DIRNAME: &str = "skills";
pub const MAX_MAP_BYTES: usize = 64 * 1024;
const MAX_SKILL_NAME_LEN: usize = 48;
const RUN_TIMEOUT: Duration = Duration::from_secs(120);
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// Resolve `<ghost_home>/world` from config/XDG without requiring a running daemon.
pub fn resolve_world_dir(env: &Env, home: &Path) -> PathBuf {
    let ghost_home = crate::config::load_config(&crate::config::Overrides::default(), env, home)
        .map(|cfg| cfg.home)
        .unwrap_or_else(|_| base_dir(env, Base::Data, home).join("ghost"));
    ghost_home.join(WORLD_DIRNAME)
}

pub fn map_path(world_dir: &Path) -> PathBuf {
    world_dir.join(MAP_FILENAME)
}

pub fn skills_dir(world_dir: &Path) -> PathBuf {
    world_dir.join(SKILLS_DIRNAME)
}

/// Safe skill slug: lowercase ASCII alphanumeric, `-`, `_`, starting with alphanumeric.
pub fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SKILL_NAME_LEN
        && name.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInfo {
    pub name: String,
    pub path: PathBuf,
    pub when: String,
    pub safety: String,
    pub executable: bool,
    pub bytes: u64,
    pub has_check: bool,
    pub shebang: String,
}

impl SkillInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "path": self.path.display().to_string(),
            "when": self.when,
            "safety": self.safety,
            "executable": self.executable,
            "bytes": self.bytes,
            "hasCheck": self.has_check,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyCheck {
    pub target: String,
    pub ok: bool,
    pub detail: String,
}

impl VerifyCheck {
    fn to_json(&self) -> Value {
        json!({ "target": self.target, "ok": self.ok, "detail": self.detail })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub ok: bool,
    pub checks: Vec<VerifyCheck>,
}

impl VerifyReport {
    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok,
            "checks": self.checks.iter().map(VerifyCheck::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn render_human(&self) -> String {
        if self.checks.is_empty() {
            return "World is empty (no map.json or skills yet).\n".to_string();
        }
        let mut out = String::new();
        for check in &self.checks {
            let mark = if check.ok { "ok" } else { "FAIL" };
            out.push_str(&format!("{mark:<4} {:<24} {}\n", check.target, check.detail));
        }
        out
    }
}

pub fn read_map(world_dir: &Path) -> Result<Option<Value>, String> {
    let path = map_path(world_dir);
    let Some(raw) = read_text(&path)? else {
        return Ok(None);
    };
    if raw.len() > MAX_MAP_BYTES {
        return Err(format!("{} exceeds the {} byte map limit.", path.display(), MAX_MAP_BYTES));
    }
    let parsed: Value = serde_json::from_str(&raw).map_err(|err| format!("{} is not valid JSON: {err}", path.display()))?;
    if !parsed.is_object() {
        return Err(format!("{} must contain a JSON object.", path.display()));
    }
    Ok(Some(parsed))
}

pub fn write_map(world_dir: &Path, raw: &str) -> Result<Value, String> {
    if raw.len() > MAX_MAP_BYTES {
        return Err(format!("{MAP_FILENAME} may be at most {MAX_MAP_BYTES} bytes; input is {}.", raw.len()));
    }
    let parsed: Value = serde_json::from_str(raw).map_err(|err| format!("Invalid JSON for {MAP_FILENAME}: {err}"))?;
    if !parsed.is_object() {
        return Err(format!("{MAP_FILENAME} must be a JSON object."));
    }
    let pretty = serde_json::to_string_pretty(&parsed).map_err(|err| err.to_string())?;
    if pretty.len() + 1 > MAX_MAP_BYTES {
        return Err(format!("{MAP_FILENAME} exceeds the {MAX_MAP_BYTES} byte ceiling when formatted."));
    }
    ensure_private_dir(world_dir).map_err(|err| err.to_string())?;
    write_json_atomic(&map_path(world_dir), &parsed).map_err(|err| err.to_string())?;
    Ok(parsed)
}

fn inspect_skill_file(name: String, path: PathBuf, meta: &std::fs::Metadata) -> SkillInfo {
    let executable = meta.permissions().mode() & 0o111 != 0;
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    let mut shebang = String::new();
    let mut when = String::new();
    let mut safety = String::new();
    for (idx, line) in content.lines().take(16).enumerate() {
        let trimmed = line.trim();
        if idx == 0 && trimmed.starts_with("#!") {
            shebang = trimmed.to_string();
            continue;
        }
        let Some(comment) = trimmed.strip_prefix('#').map(str::trim) else { continue };
        let low = comment.to_ascii_lowercase();
        if when.is_empty() {
            if let Some(rest) = low.strip_prefix("when:").map(|_| &comment[5..]) {
                when = rest.trim().to_string();
            } else if let Some(rest) = low.strip_prefix("description:").map(|_| &comment[12..]) {
                when = rest.trim().to_string();
            }
        }
        if safety.is_empty()
            && let Some(rest) = low.strip_prefix("safety:").map(|_| &comment[7..])
        {
            safety = rest.trim().to_string();
        }
    }
    if safety.is_empty() {
        safety = "unspecified".to_string();
    }
    let has_check = content.contains("--check");
    SkillInfo { name, path, when, safety, executable, bytes: meta.len(), has_check, shebang }
}

/// List valid regular-file skills inside `world/skills/`, sorted by name.
pub fn list_skills(world_dir: &Path) -> Result<Vec<SkillInfo>, String> {
    let dir = skills_dir(world_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.to_string()),
    };
    let mut skills = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        if !is_valid_skill_name(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.file_type().is_file() {
            continue;
        }
        skills.push(inspect_skill_file(name, path, &meta));
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(skills)
}

fn validated_skill_path(world_dir: &Path, name: &str) -> Result<(PathBuf, std::fs::Metadata), String> {
    if !is_valid_skill_name(name) {
        return Err(format!("Invalid skill name \"{name}\": use lowercase letters, digits, `-`, or `_`."));
    }
    let path = skills_dir(world_dir).join(name);
    let meta = std::fs::symlink_metadata(&path).map_err(|_| format!("Skill \"{name}\" not found in {}.", skills_dir(world_dir).display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("Refusing non-regular skill \"{name}\" (symlinks and directories are not allowed)."));
    }
    Ok((path, meta))
}

fn child_env(world_dir: &Path, env: &Env) -> Env {
    let mut out = env.clone();
    out.insert("GHOST_WORLD_DIR".to_string(), world_dir.display().to_string());
    out.insert("GHOST_WORLD_MAP".to_string(), map_path(world_dir).display().to_string());
    out
}

/// Execute `world/skills/<name>` with `args`, streaming stdout into `stdout` and stderr into `stderr`.
pub fn run_skill(
    world_dir: &Path,
    name: &str,
    args: &[String],
    env: &Env,
    cwd: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<i32, String> {
    let (path, meta) = validated_skill_path(world_dir, name)?;
    if meta.permissions().mode() & 0o111 == 0 {
        return Err(format!("Skill \"{name}\" is not executable (`chmod 700 {}`).", path.display()));
    }
    let path_str = path.to_string_lossy().into_owned();
    let mut argv: Vec<&str> = Vec::with_capacity(1 + args.len());
    argv.push(&path_str);
    argv.extend(args.iter().map(String::as_str));
    let env = child_env(world_dir, env);
    let abort = Abort::new();
    let exit = run_process(
        ProcessOptions { argv: &argv, cwd, env: &env, abort: &abort, timeout: Some(RUN_TIMEOUT), stdin: None, merge_stderr: false, tick: false },
        |chunk| {
            let _ = stdout.write_all(chunk.as_bytes());
            let _ = stdout.flush();
        },
    );
    if !exit.stderr.is_empty() {
        let _ = stderr.write_all(exit.stderr.as_bytes());
        let _ = stderr.flush();
    }
    if let Some(err) = exit.spawn_error {
        return Err(format!("Failed to start skill \"{name}\": {err}"));
    }
    if exit.timed_out {
        return Err(format!("Skill \"{name}\" timed out after {}s.", RUN_TIMEOUT.as_secs()));
    }
    Ok(exit.code.unwrap_or(1))
}

/// Move `world/skills/<name>` into recoverable Trash via `gio trash`.
pub fn prune_skill(world_dir: &Path, name: &str, env: &Env) -> Result<PathBuf, String> {
    let (path, _) = validated_skill_path(world_dir, name)?;
    trash_path(&path, env).map_err(|err| err.message)?;
    Ok(path)
}

fn check_syntax(skill: &SkillInfo, env: &Env) -> Option<(bool, String)> {
    let path_str = skill.path.to_string_lossy().into_owned();
    let (bin, argv): (&str, Vec<&str>) = if skill.shebang.contains("python") {
        ("python3", vec!["-B", "-c", "import ast,sys;ast.parse(open(sys.argv[1],encoding='utf-8').read(),sys.argv[1])", &path_str])
    } else if skill.shebang.contains("bash") {
        ("bash", vec!["-n", &path_str])
    } else if skill.shebang.ends_with("/sh") || skill.shebang.contains(" sh") {
        ("sh", vec!["-n", &path_str])
    } else {
        return None;
    };
    if which(bin, env).is_none() {
        return Some((false, format!("interpreter `{bin}` not found in PATH")));
    }
    match run_command(bin, &argv, env, CHECK_TIMEOUT) {
        Ok(res) if res.code == 0 => Some((true, format!("{bin} syntax ok"))),
        Ok(res) => Some((false, format!("{bin} syntax error: {}", res.stderr.trim()))),
        Err(err) => Some((false, format!("{bin} check failed: {err:?}"))),
    }
}

/// Verify `map.json` (JSON validity, listed `apps` in PATH, `repos` on disk) and all skills.
pub fn verify_world(world_dir: &Path, env: &Env, home: &Path) -> VerifyReport {
    let mut checks = Vec::new();

    match read_map(world_dir) {
        Ok(None) => {}
        Err(err) => checks.push(VerifyCheck { target: MAP_FILENAME.into(), ok: false, detail: err }),
        Ok(Some(map)) => {
            let bytes = std::fs::metadata(map_path(world_dir)).map(|m| m.len()).unwrap_or(0);
            checks.push(VerifyCheck { target: MAP_FILENAME.into(), ok: true, detail: format!("valid JSON object ({bytes} B)") });
            if let Some(apps) = map.get("apps") {
                let names: Vec<&str> = match apps {
                    Value::Object(obj) => obj.keys().map(String::as_str).collect(),
                    Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
                    _ => Vec::new(),
                };
                for app in names {
                    let found = which(app, env).is_some();
                    checks.push(VerifyCheck {
                        target: format!("app:{app}"),
                        ok: found,
                        detail: if found { "in PATH".into() } else { "missing from PATH".into() },
                    });
                }
            }
            if let Some(repos) = map.get("repos").and_then(Value::as_array) {
                for repo in repos.iter().filter_map(Value::as_str) {
                    let expanded = expand_home(repo, home);
                    let exists = expanded.is_dir();
                    checks.push(VerifyCheck {
                        target: format!("repo:{repo}"),
                        ok: exists,
                        detail: if exists { "directory exists".into() } else { "directory missing".into() },
                    });
                }
            }
        }
    }

    let dir = skills_dir(world_dir);
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut names: Vec<(String, PathBuf)> = entries.flatten().filter_map(|e| e.file_name().into_string().ok().map(|n| (n, e.path()))).collect();
        names.sort_by(|a, b| a.0.cmp(&b.0));
        let env_for_skill = child_env(world_dir, env);
        for (name, path) in names {
            if !is_valid_skill_name(&name) {
                checks.push(VerifyCheck { target: format!("skill:{name}"), ok: false, detail: "invalid skill filename".into() });
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if !meta.file_type().is_file() {
                checks.push(VerifyCheck { target: format!("skill:{name}"), ok: false, detail: "symlink or directory refused".into() });
                continue;
            }
            let skill = inspect_skill_file(name.clone(), path.clone(), &meta);
            if !skill.executable {
                checks.push(VerifyCheck { target: format!("skill:{name}"), ok: false, detail: "not executable (need chmod 700)".into() });
                continue;
            }
            if let Some((ok, detail)) = check_syntax(&skill, env)
                && !ok
            {
                checks.push(VerifyCheck { target: format!("skill:{name}"), ok: false, detail });
                continue;
            }
            if skill.has_check {
                let path_str = path.to_string_lossy().into_owned();
                match run_command(&path_str, &["--check"], &env_for_skill, CHECK_TIMEOUT) {
                    Ok(res) if res.code == 0 => {
                        let summary = res.stdout.lines().next().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("--check passed");
                        checks.push(VerifyCheck { target: format!("skill:{name}"), ok: true, detail: summary.to_string() });
                    }
                    Ok(res) => {
                        let msg = res.stderr.trim();
                        let msg = if msg.is_empty() { res.stdout.trim() } else { msg };
                        checks.push(VerifyCheck {
                            target: format!("skill:{name}"),
                            ok: false,
                            detail: format!("--check exited {}: {}", res.code, crate::text::clean_line(msg, 120)),
                        });
                    }
                    Err(err) => checks.push(VerifyCheck { target: format!("skill:{name}"), ok: false, detail: format!("--check failed: {err:?}") }),
                }
            } else {
                checks.push(VerifyCheck { target: format!("skill:{name}"), ok: true, detail: format!("executable ({} B)", skill.bytes) });
            }
        }
    }

    let ok = checks.iter().all(|c| c.ok);
    VerifyReport { ok, checks }
}

pub fn render_overview(world_dir: &Path, map: Option<&Value>, skills: &[SkillInfo]) -> String {
    let mut out = format!("World: {}\n", world_dir.display());
    match map {
        Some(Value::Object(obj)) => {
            let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
            out.push_str(&format!("Map:   {} keys ({})\n", keys.len(), keys.join(", ")));
        }
        _ => out.push_str("Map:   none (`ghost world map set <file>`)\n"),
    }
    if skills.is_empty() {
        out.push_str("Skills: none\n");
    } else {
        out.push_str(&format!("Skills ({}):\n", skills.len()));
        for s in skills {
            let when = if s.when.is_empty() { "-" } else { &s.when };
            out.push_str(&format!("  {:<20} [{}] {}\n", s.name, s.safety, when));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn scratch() -> (PathBuf, Env) {
        let root = std::env::temp_dir().join(format!("ghost-world-test-{}", crate::random::uuid()));
        std::fs::create_dir_all(&root).unwrap();
        let env = Env::from([
            ("PATH".to_string(), std::env::var("PATH").unwrap_or_default()),
            ("HOME".to_string(), root.display().to_string()),
            ("XDG_DATA_HOME".to_string(), root.join("data").display().to_string()),
        ]);
        (root, env)
    }

    fn write_exec(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn validates_skill_names_strictly() {
        assert!(is_valid_skill_name("review-prep"));
        assert!(is_valid_skill_name("gh_checkup2"));
        assert!(!is_valid_skill_name(""));
        assert!(!is_valid_skill_name(".hidden"));
        assert!(!is_valid_skill_name("../escape"));
        assert!(!is_valid_skill_name("a/b"));
        assert!(!is_valid_skill_name("Upper"));
        assert!(!is_valid_skill_name("-leading-dash"));
    }

    #[test]
    fn writes_and_reads_map_privately_with_object_and_size_guards() {
        let (root, _) = scratch();
        let wdir = root.join("world");
        assert!(read_map(&wdir).unwrap().is_none());
        assert!(write_map(&wdir, "[1,2]").is_err(), "array rejected");
        assert!(write_map(&wdir, &format!("{{\"big\":\"{}\"}}", "x".repeat(MAX_MAP_BYTES))).is_err(), "oversize rejected");

        let saved = write_map(&wdir, r#"{"apps":["sh"],"quirks":{"hey":"move --to feed"}}"#).unwrap();
        assert_eq!(saved["quirks"]["hey"], "move --to feed");
        assert_eq!(std::fs::metadata(&wdir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(map_path(&wdir)).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(read_map(&wdir).unwrap(), Some(saved));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn lists_runs_verifies_and_prunes_skills_while_refusing_symlinks() {
        let (root, env) = scratch();
        let wdir = root.join("world");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        write_map(&wdir, &json!({ "apps": ["sh"], "repos": [repo.display().to_string()] }).to_string()).unwrap();

        let skill = skills_dir(&wdir).join("demo-skill");
        write_exec(
            &skill,
            "#!/bin/sh\n# when: Demo check\n# safety: read-only\nif [ \"$1\" = \"--check\" ]; then echo 'demo ok'; exit 0; fi\nprintf 'arg=%s map=%s\\n' \"$1\" \"$GHOST_WORLD_MAP\"\n",
        );

        let listed = list_skills(&wdir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "demo-skill");
        assert_eq!(listed[0].when, "Demo check");
        assert_eq!(listed[0].safety, "read-only");
        assert!(listed[0].has_check);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_skill(&wdir, "demo-skill", &["--flag".to_string()], &env, &root, &mut out, &mut err).unwrap();
        assert_eq!(code, 0);
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("arg=--flag"), "{stdout}");
        assert!(stdout.contains(&map_path(&wdir).display().to_string()), "{stdout}");

        let report = verify_world(&wdir, &env, &root);
        assert!(report.ok, "{:?}", report.checks);
        assert!(report.checks.iter().any(|c| c.target == "skill:demo-skill" && c.detail == "demo ok"));

        // Symlinked skill is refused by run and flagged by verify.
        let link = skills_dir(&wdir).join("evil-link");
        symlink(&skill, &link).unwrap();
        assert!(run_skill(&wdir, "evil-link", &[], &env, &root, &mut Vec::new(), &mut Vec::new()).is_err());
        let bad = verify_world(&wdir, &env, &root);
        assert!(!bad.ok);
        std::fs::remove_file(&link).unwrap();

        if which("gio", &env).is_some() {
            prune_skill(&wdir, "demo-skill", &env).unwrap();
            assert!(!skill.exists());
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
