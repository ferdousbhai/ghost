//! Stateless mid-turn frontier cloud offload (`ghost cloud`):
//! runs coding (`--cwd <repo>`), complex reasoning, sanitized queries, or
//! polished artifact writing (`--out <file>`) on the first available,
//! non-exhausted cloud CLI (`agy → claude → codex`), reusing `quota.rs` and
//! `process.rs` with zero new dependencies.
//!
//! Hardening borrowed from `#137`/`#139` (zero latency, zero new deps, zero user friction):
//! 1. **Stateless / ephemeral CLI flags** on every invocation (no session files,
//!    no saved memories, no slash commands, no MCP sprawl; automatic fallback if
//!    an older CLI binary does not recognize an optional hardening flag):
//!    - `agy`: `--print --output-format text --new-project --disable-slash-commands --sandbox`
//!    - `claude`: `--print --output-format text --no-session-persistence --safe-mode --strict-mcp-config --disable-slash-commands --system-prompt ...`
//!      (plus `--tools ""` when `--cwd` is unset; intentionally avoids `--bare` because
//!      `claude --bare` disables OAuth/keychain subscription auth!)
//!    - `codex exec`: `--ephemeral --no-read-memories --ignore-user-config --ignore-rules --skip-git-repo-check --color never -s read-only|workspace-write -C <dir> -o <out>`
//! 2. **Identity-free minimal prompt**: never passes `instructions.md`, persona,
//!    `~/Documents` (`--add-dir`), `$HOME`, or Ghost conversation history.
//! 3. **Least-privilege sandboxing**: isolated `0700` scratch dir + zero/read-only
//!    tools when `--cwd` is unset; workspace-scoped sandbox when `--cwd <repo>` is set.
//! 4. **High-precision, zero-false-positive pre-flight guard** (`#132`): blocks ONLY
//!    unambiguous secret formats (PEM/SSH private keys, Bearer/API key tokens matching
//!    `log::redact_str`, vendor secret prefixes) and explicit private data stores
//!    (`$HOME` root as `--cwd`, `~/Documents`, `~/WhatsApp`, `~/Telegram`, `~/Signal`,
//!    `~/.local/share/ghost`, `~/.local/share/for-you`, `~/.ssh`, `~/.gnupg`, `~/.aws`).
use crate::abort::Abort;
use crate::agy_turn::find_agent;
use crate::claude_turn::find_claude;
use crate::codex_turn::find_codex;
use crate::config::{Overrides, load_config};
use crate::env::Env;
use crate::log::redact_str;
use crate::process::{ProcessOptions, run_process};
use crate::quota::{OrderEntry, QuotaTracker, RuntimeKind, default_order_entries, looks_like_quota_error, signed_out_runtime};
use crate::xdg::{expand_home, resolve};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const CLOUD_FALLBACK_ORDER: [RuntimeKind; 3] = [RuntimeKind::Agy, RuntimeKind::Claude, RuntimeKind::Codex];
const CLOUD_OFFLOAD_TIMEOUT: Duration = Duration::from_secs(600);

const PRIVATE_HOME_SUBDIRS: [&str; 9] =
    ["Documents", "WhatsApp", "Telegram", "Signal", ".local/share/ghost", ".local/share/for-you", ".ssh", ".gnupg", ".aws"];

const ISOLATED_SYSTEM_PROMPT: &str =
    "You are answering a stateless cloud offload request. Produce a clean, direct, self-contained answer or artifact with no unnecessary preamble.";
const REPO_SYSTEM_PROMPT: &str = "You are answering a stateless cloud offload request scoped to the current repository. Complete the requested coding or artifact task cleanly and report concise results.";

/// One unambiguous sensitive-data hit from [`check_sensitive`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SensitiveHit {
    pub category: &'static str,
    pub detail: String,
}

fn has_pem_private_key(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    upper.contains("-----BEGIN ") && upper.contains("PRIVATE KEY-----")
}

fn has_vendor_secret_token(text: &str) -> Option<&'static str> {
    for raw in text.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '`')) {
        let tok = raw.trim_matches(|c: char| matches!(c, ':' | '.' | ','));
        for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"] {
            if let Some(rest) = tok.strip_prefix(prefix)
                && rest.len() >= 16
                && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Some("github_token");
            }
        }
        for prefix in ["xoxb-", "xoxp-", "xoxa-", "xoxr-"] {
            if let Some(rest) = tok.strip_prefix(prefix)
                && rest.len() >= 16
                && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Some("slack_token");
            }
        }
        if let Some(rest) = tok.strip_prefix("AKIA")
            && rest.len() == 16
            && rest.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return Some("aws_access_key");
        }
    }
    None
}

fn matches_private_home_rel(rel: &str) -> Option<&'static str> {
    let trimmed = rel.trim_start_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    for subdir in PRIVATE_HOME_SUBDIRS {
        let sub_low = subdir.to_ascii_lowercase();
        if lower == sub_low || lower.starts_with(&format!("{sub_low}/")) {
            return Some(subdir);
        }
    }
    None
}

fn private_path_in_prompt(prompt: &str, home: &Path) -> Option<String> {
    let home_str = home.to_string_lossy();
    let home_prefix = format!("{}/", home_str.trim_end_matches('/'));
    for raw in prompt.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ')' | '[' | ']' | '{' | '}' | '`' | ',' | ';' | '<' | '>'))
    {
        let tok = raw.trim_matches(|c: char| matches!(c, ':' | '.'));
        if tok.is_empty() {
            continue;
        }
        let rel = if let Some(rest) = tok.strip_prefix("~/") {
            Some(rest)
        } else if let Some(rest) = tok.strip_prefix("$HOME/") {
            Some(rest)
        } else if let Some(rest) = tok.strip_prefix("${HOME}/") {
            Some(rest)
        } else if !home_prefix.is_empty() && tok.starts_with(&home_prefix) {
            Some(&tok[home_prefix.len()..])
        } else if let Some(after_home) = tok.strip_prefix("/home/").or_else(|| tok.strip_prefix("/Users/")) {
            after_home.split_once('/').map(|(_, rest)| rest)
        } else {
            None
        };
        if let Some(rel) = rel
            && let Some(subdir) = matches_private_home_rel(rel)
        {
            return Some(format!("~/{subdir}"));
        }
    }
    None
}

fn is_private_cwd(cwd: &Path, home: &Path) -> Option<String> {
    let canon_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let canon_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| resolve(home, cwd));
    if canon_cwd == canon_home || cwd == home {
        return Some("$HOME root".to_string());
    }
    for subdir in PRIVATE_HOME_SUBDIRS {
        let target = canon_home.join(subdir);
        if canon_cwd == target || canon_cwd.starts_with(&target) {
            return Some(format!("~/{subdir}"));
        }
        let lexical = home.join(subdir);
        if cwd == lexical || cwd.starts_with(&lexical) {
            return Some(format!("~/{subdir}"));
        }
    }
    if let Ok(rel) = canon_cwd.strip_prefix(&canon_home) {
        let mut comps = rel.components();
        if let Some(Component::Normal(first)) = comps.next() {
            let name = first.to_string_lossy();
            if name == ".ssh" || name == ".gnupg" || name == ".aws" {
                return Some(format!("~/{name}"));
            }
        }
    }
    None
}

/// High-precision, zero-false-positive pre-flight check for unambiguous secrets and explicit private data stores.
pub fn check_sensitive(prompt: &str, cwd: Option<&Path>, input_file: Option<&Path>, home: &Path) -> Vec<SensitiveHit> {
    let mut hits = Vec::new();
    if has_pem_private_key(prompt) {
        hits.push(SensitiveHit { category: "private_key", detail: "PEM/SSH private key block".to_string() });
    }
    if redact_str(prompt) != prompt {
        hits.push(SensitiveHit { category: "api_key_or_token", detail: "inline Bearer/API key token".to_string() });
    } else if let Some(kind) = has_vendor_secret_token(prompt) {
        hits.push(SensitiveHit { category: kind, detail: format!("inline {kind}") });
    }
    if let Some(dir) = cwd.and_then(|p| is_private_cwd(p, home)) {
        hits.push(SensitiveHit { category: "private_directory", detail: format!("--cwd points to {dir}") });
    } else if let Some(dir) = input_file.and_then(|p| is_private_cwd(p, home)) {
        hits.push(SensitiveHit { category: "private_directory", detail: format!("--file points inside {dir}") });
    } else if let Some(path) = private_path_in_prompt(prompt, home) {
        hits.push(SensitiveHit { category: "private_directory", detail: format!("prompt references {path}") });
    }
    hits
}

pub fn format_sensitive_block(hits: &[SensitiveHit]) -> String {
    let cats: Vec<&str> = hits.iter().map(|h| h.category).collect();
    let details: Vec<&str> = hits.iter().map(|h| h.detail.as_str()).collect();
    format!(
        "Nothing was sent to cloud. Blocked unambiguous sensitive data ({}): {}.\n\
         Try: remove secrets/private paths (use placeholders or a code repo `--cwd`), or confirm with the owner via `ask_question` before passing `--allow-sensitive`.",
        cats.join(", "),
        details.join("; ")
    )
}

fn find_cloud_bin(rt: RuntimeKind, env: &Env) -> Option<PathBuf> {
    match rt {
        RuntimeKind::Agy => find_agent(env),
        RuntimeKind::Claude => find_claude(env),
        RuntimeKind::Codex => find_codex(env),
        RuntimeKind::Local => None,
    }
}

/// Resolve ordered cloud runtime candidates (`agy → claude → codex`, respecting `config.model_order` and Omarchy quota).
pub fn resolve_cloud_candidates(env: &Env, home: &Path, pinned: Option<RuntimeKind>, quota: &QuotaTracker) -> Result<Vec<RuntimeKind>, String> {
    if let Some(rt) = pinned {
        if !rt.is_cloud() {
            return Err(format!("`{}` is not a cloud runtime. Try: --runtime agy, claude, or codex", rt.as_str()));
        }
        if find_cloud_bin(rt, env).is_none() {
            return Err(format!(
                "Cloud runtime `{}` is not installed. Try: `omarchy agent account add {}` or omit `--runtime` to auto-select.",
                rt.as_str(),
                rt.as_str()
            ));
        }
        return Ok(vec![rt]);
    }

    let raw_order: Vec<OrderEntry> =
        load_config(&Overrides::default(), env, home).ok().and_then(|cfg| cfg.model_order).unwrap_or_else(default_order_entries);
    let mut order: Vec<RuntimeKind> = Vec::new();
    for entry in raw_order {
        if let Some(rt) = entry.runtime_kind().filter(|rt| rt.is_cloud())
            && !order.contains(&rt)
        {
            order.push(rt);
        }
    }
    for rt in CLOUD_FALLBACK_ORDER {
        if !order.contains(&rt) {
            order.push(rt);
        }
    }

    let mut ready = Vec::new();
    let mut held = Vec::new();
    for rt in order {
        if find_cloud_bin(rt, env).is_none() {
            continue;
        }
        let sub_accounts = crate::accounts::list_sub_accounts(env, home, rt);
        let any_ready = if sub_accounts.is_empty() {
            let st = quota.status(rt);
            !st.exhausted && !st.signed_out
        } else {
            sub_accounts.iter().any(|a| {
                let st = quota.account_status(rt, &a.id);
                !st.exhausted && !st.signed_out
            })
        };
        if any_ready {
            ready.push(rt);
        } else {
            held.push(rt);
        }
    }
    ready.extend(held);
    if ready.is_empty() {
        return Err(
            "No cloud CLI (`agy`, `claude`, `codex`) is installed on this machine. Try: `ghost setup --mode cloud` or `omarchy agent account add agy`."
                .to_string(),
        );
    }
    Ok(ready)
}

/// Request options for [`run_cloud_offload`].
pub struct CloudRequest {
    pub prompt: String,
    pub cwd: Option<PathBuf>,
    pub input_file: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub runtime: Option<RuntimeKind>,
    pub overwrite: bool,
    pub dry_run: bool,
    pub allow_sensitive: bool,
}

/// Result of a completed or dry-run [`run_cloud_offload`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudResult {
    pub runtime: RuntimeKind,
    pub candidates: Vec<RuntimeKind>,
    pub isolated: bool,
    pub cwd_label: String,
    pub text: String,
    pub out_path: Option<PathBuf>,
    pub bytes: usize,
    pub lines: usize,
    pub dry_run: bool,
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn create() -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("ghost-cloud-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create isolated scratch directory: {e}"))?;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        Ok(Self(dir))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TempFileCleanup(PathBuf);

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_artifact_atomic(path: &Path, content: &str, overwrite: bool, env: &Env) -> Result<(), String> {
    if path.exists() {
        if !overwrite {
            return Err(format!(
                "Nothing was written: output file `{}` already exists. Try: choose a new `--out` path, or re-run with `--overwrite`.",
                path.display()
            ));
        }
        // Recoverable overwrite: move existing file to Trash first; if Trash tool is unavailable, save a sibling backup.
        if crate::trash::trash_path(path, env).is_err() {
            let mut backup = path.as_os_str().to_os_string();
            backup.push(".bak");
            let _ = std::fs::copy(path, PathBuf::from(backup));
        }
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("Cannot create directory {}: {e}", parent.display()))?;
    }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".ghost-cloud-out-{}.tmp", crate::random::uuid()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp)
        .map_err(|e| format!("Cannot create {}: {e}", path.display()))?;
    if let Err(err) = file.write_all(content.as_bytes()).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("Cannot write {}: {err}", path.display()));
    }
    drop(file);
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("Cannot save {}: {err}", path.display()));
    }
    Ok(())
}

fn looks_like_unknown_flag(stderr: &str) -> bool {
    let low = stderr.to_ascii_lowercase();
    low.contains("unknown option")
        || low.contains("unknown flag")
        || low.contains("unexpected argument")
        || low.contains("flag provided but not defined")
        || low.contains("unrecognized option")
}

fn looks_like_signed_out(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    [
        "not logged in",
        "please run /login",
        "sign-in expired",
        "waiting for auth",
        "not signed in",
        "authentication required",
        "login required",
        "unauthenticated",
        "no credentials",
        "run `agy login`",
        "run `codex login`",
    ]
    .iter()
    .any(|needle| low.contains(needle))
}

fn cloud_child_env(base: &Env) -> Env {
    let mut env = base.clone();
    env.entry("NO_COLOR".to_string()).or_insert_with(|| "1".to_string());
    env.entry("CLICOLOR".to_string()).or_insert_with(|| "0".to_string());
    env
}

/// Build primary (fully hardened stateless/sandboxed) and fallback (compatible with older CLI versions)
/// argument vectors for one cloud runtime. Never passes `--add-dir Documents`, `instructions.md`, or `--bare`.
fn build_cloud_argv(
    rt: RuntimeKind,
    bin: &str,
    exec_cwd: &Path,
    isolated: bool,
    agy_prompt: &str,
    codex_out: Option<&Path>,
) -> (Vec<String>, Vec<String>) {
    let sys_prompt = if isolated { ISOLATED_SYSTEM_PROMPT } else { REPO_SYSTEM_PROMPT };
    match rt {
        RuntimeKind::Agy => {
            // `agy --print=<prompt>` is a string flag (must attach the prompt via `=` after other flags).
            let mode = if isolated { "plan" } else { "accept-edits" };
            let print_flag = format!("--print={agy_prompt}");
            let primary = vec![
                bin.to_string(),
                "--output-format".into(),
                "text".into(),
                "--new-project".into(),
                "--disable-slash-commands".into(),
                "--sandbox".into(),
                "--mode".into(),
                mode.into(),
                print_flag.clone(),
            ];
            let fallback = vec![bin.to_string(), "--output-format".into(), "text".into(), print_flag];
            (primary, fallback)
        }
        RuntimeKind::Claude => {
            // NOTE: `--safe-mode` disables CLAUDE.md, hooks, plugins, skills, and auto-memory while
            // preserving OAuth subscription auth (unlike `--bare`, which explicitly disables OAuth/keychain!).
            let mut primary = vec![
                bin.to_string(),
                "--print".into(),
                "--output-format".into(),
                "text".into(),
                "--no-session-persistence".into(),
                "--safe-mode".into(),
                "--strict-mcp-config".into(),
                "--disable-slash-commands".into(),
                "--system-prompt".into(),
                sys_prompt.into(),
            ];
            let mut fallback = vec![
                bin.to_string(),
                "--print".into(),
                "--output-format".into(),
                "text".into(),
                "--no-session-persistence".into(),
                "--system-prompt".into(),
                sys_prompt.into(),
            ];
            if isolated {
                primary.push("--tools".into());
                primary.push(String::new());
                fallback.push("--tools".into());
                fallback.push(String::new());
            }
            (primary, fallback)
        }
        RuntimeKind::Codex => {
            let sandbox = if isolated { "read-only" } else { "workspace-write" };
            let cwd_str = exec_cwd.display().to_string();
            let mut primary = vec![
                bin.to_string(),
                "exec".into(),
                "--ephemeral".into(),
                "--no-read-memories".into(),
                "--ignore-user-config".into(),
                "--ignore-rules".into(),
                "--skip-git-repo-check".into(),
                "--color".into(),
                "never".into(),
                "-s".into(),
                sandbox.into(),
                "-C".into(),
                cwd_str.clone(),
            ];
            let mut fallback = vec![
                bin.to_string(),
                "exec".into(),
                "--ephemeral".into(),
                "--skip-git-repo-check".into(),
                "--color".into(),
                "never".into(),
                "-s".into(),
                sandbox.into(),
                "-C".into(),
                cwd_str,
            ];
            if let Some(out) = codex_out {
                let out_str = out.display().to_string();
                primary.push("-o".into());
                primary.push(out_str.clone());
                fallback.push("-o".into());
                fallback.push(out_str);
            }
            primary.push("-".into());
            fallback.push("-".into());
            (primary, fallback)
        }
        RuntimeKind::Local => (Vec::new(), Vec::new()),
    }
}

fn invoke_cloud_argv(
    argv: &[String],
    exec_cwd: &Path,
    stdin_text: Option<&str>,
    env: &Env,
    abort: &Abort,
) -> (Option<i32>, bool, Option<String>, String, String) {
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    let mut stdout = String::new();
    let exit = run_process(
        ProcessOptions {
            argv: &refs,
            cwd: exec_cwd,
            env,
            abort,
            timeout: Some(CLOUD_OFFLOAD_TIMEOUT),
            stdin: stdin_text,
            merge_stderr: false,
            tick: false,
        },
        |chunk| stdout.push_str(chunk),
    );
    (exit.code, exit.timed_out, exit.spawn_error, stdout, exit.stderr)
}

fn run_single_cloud_runtime(
    rt: RuntimeKind,
    account: Option<&crate::accounts::SubAccount>,
    prompt: &str,
    exec_cwd: &Path,
    isolated: bool,
    env: &Env,
    abort: &Abort,
) -> Result<String, String> {
    let Some(bin_path) = find_cloud_bin(rt, env) else {
        return Err(format!("Cloud runtime `{}` is not installed.", rt.as_str()));
    };
    let bin = bin_path.to_string_lossy().into_owned();
    let mut child_env = cloud_child_env(env);
    if let Some(acct) = account {
        crate::accounts::apply_sub_account_env(rt, acct.config_dir.as_deref(), &mut child_env);
    }
    let codex_tmp =
        (rt == RuntimeKind::Codex).then(|| TempFileCleanup(std::env::temp_dir().join(format!("ghost-cloud-codex-{}.txt", crate::random::uuid()))));
    let combined_prompt = format!("{}\n\n{prompt}", if isolated { ISOLATED_SYSTEM_PROMPT } else { REPO_SYSTEM_PROMPT });
    let stdin_payload: Option<&str> = match rt {
        RuntimeKind::Agy => None,
        RuntimeKind::Claude => Some(prompt),
        RuntimeKind::Codex => Some(&combined_prompt),
        RuntimeKind::Local => None,
    };

    let (primary_argv, fallback_argv) = build_cloud_argv(rt, &bin, exec_cwd, isolated, &combined_prompt, codex_tmp.as_ref().map(|t| t.0.as_path()));
    let (mut code, mut timed_out, mut spawn_error, mut stdout, mut stderr) =
        invoke_cloud_argv(&primary_argv, exec_cwd, stdin_payload, &child_env, abort);

    // Graceful compatibility fallback if an older CLI rejects an optional hardening flag before producing output.
    if spawn_error.is_none()
        && !timed_out
        && code != Some(0)
        && stdout.trim().is_empty()
        && looks_like_unknown_flag(&stderr)
        && fallback_argv != primary_argv
    {
        if let Some(tmp) = &codex_tmp {
            let _ = std::fs::remove_file(&tmp.0);
        }
        (code, timed_out, spawn_error, stdout, stderr) = invoke_cloud_argv(&fallback_argv, exec_cwd, stdin_payload, &child_env, abort);
    }

    if let Some(err) = spawn_error {
        return Err(format!("Failed to start `{}`: {err}", rt.as_str()));
    }
    if timed_out {
        return Err(format!("`{}` timed out after {}s.", rt.as_str(), CLOUD_OFFLOAD_TIMEOUT.as_secs()));
    }
    if code != Some(0) {
        let combined = format!("{}\n{}", stderr.trim(), stdout.trim()).trim().to_string();
        if looks_like_signed_out(&combined) {
            return Err(rt.signed_out_message());
        }
        let detail = if combined.is_empty() {
            format!("`{}` exited with code {}", rt.as_str(), code.unwrap_or(1))
        } else {
            crate::local_turn::clean_terminal_output(&combined)
        };
        return Err(detail);
    }

    if let Some(tmp) = &codex_tmp
        && let Ok(from_file) = std::fs::read_to_string(&tmp.0)
        && !from_file.trim().is_empty()
    {
        return Ok(crate::local_turn::clean_terminal_output(&from_file));
    }
    Ok(crate::local_turn::clean_terminal_output(&stdout))
}

/// Validate, check sensitive-data policy, and execute (or preview) a stateless cloud offload turn.
pub fn run_cloud_offload(req: &CloudRequest, env: &Env, home: &Path, process_cwd: &Path) -> Result<CloudResult, (bool, String)> {
    // `(is_usage_error, message)` lets CLI return exit 2 for usage/safety blocks vs exit 1 for runtime failures.
    let resolved_cwd: Option<PathBuf> = match &req.cwd {
        Some(raw) => {
            let expanded = expand_home(&raw.to_string_lossy(), home);
            let full = if expanded.is_absolute() { expanded } else { process_cwd.join(expanded) };
            if !full.is_dir() {
                return Err((
                    true,
                    format!("Directory not found: {}. Try: verify the path with `ls`, or omit `--cwd` for isolated query mode.", raw.display()),
                ));
            }
            Some(full)
        }
        None => None,
    };

    let resolved_out: Option<PathBuf> = req.out.as_ref().map(|raw| {
        let expanded = expand_home(&raw.to_string_lossy(), home);
        if expanded.is_absolute() { expanded } else { process_cwd.join(expanded) }
    });

    if let Some(out) = &resolved_out
        && out.exists()
        && !req.overwrite
    {
        return Err((
            true,
            format!(
                "Nothing was sent to cloud: output file `{}` already exists. Try: choose a new `--out` path, or pass `--overwrite` (moves existing file to Trash first).",
                out.display()
            ),
        ));
    }

    let resolved_input_file: Option<PathBuf> = req.input_file.as_ref().map(|raw| {
        let expanded = expand_home(&raw.to_string_lossy(), home);
        if expanded.is_absolute() { expanded } else { process_cwd.join(expanded) }
    });

    if !req.allow_sensitive {
        let hits = check_sensitive(&req.prompt, resolved_cwd.as_deref(), resolved_input_file.as_deref(), home);
        if !hits.is_empty() {
            return Err((true, format_sensitive_block(&hits)));
        }
    }

    let quota = QuotaTracker::new(env.clone(), home.to_path_buf());
    let candidates = resolve_cloud_candidates(env, home, req.runtime, &quota).map_err(|msg| (false, msg))?;
    let primary = candidates[0];
    let isolated = resolved_cwd.is_none();
    let cwd_label = resolved_cwd.as_ref().map_or_else(|| "<isolated-scratch>".to_string(), |p| p.display().to_string());

    if req.dry_run {
        return Ok(CloudResult {
            runtime: primary,
            candidates,
            isolated,
            cwd_label,
            text: String::new(),
            out_path: resolved_out,
            bytes: req.prompt.len(),
            lines: req.prompt.lines().count(),
            dry_run: true,
        });
    }

    let _scratch = if isolated { Some(ScratchDir::create().map_err(|e| (false, e))?) } else { None };
    let exec_cwd = match (&resolved_cwd, &_scratch) {
        (Some(dir), _) => dir.clone(),
        (None, Some(s)) => s.0.clone(),
        (None, None) => unreachable!(),
    };
    let abort = Abort::new();

    let mut last_err = String::new();
    for (idx, rt) in candidates.iter().copied().enumerate() {
        let mut sub_accounts = crate::accounts::list_sub_accounts(env, home, rt);
        // Prefer ready accounts first (Omarchy-active first, then highest remaining quota).
        sub_accounts.sort_by_key(|a| {
            let st = quota.account_status(rt, &a.id);
            let held = u8::from(st.exhausted || st.signed_out);
            let active_rank = u8::from(!a.omarchy_active);
            let inv_pct = 100u8.saturating_sub(st.remaining_percent.unwrap_or(50));
            (held, active_rank, inv_pct)
        });
        let attempts: Vec<Option<crate::accounts::SubAccount>> =
            if sub_accounts.is_empty() { vec![None] } else { sub_accounts.into_iter().map(Some).collect() };
        let mut runtime_succeeded = false;
        for (acct_idx, acct) in attempts.iter().enumerate() {
            match run_single_cloud_runtime(rt, acct.as_ref(), &req.prompt, &exec_cwd, isolated, env, &abort) {
                Ok(text) => {
                    let final_text = if text.is_empty() || text.ends_with('\n') { text } else { format!("{text}\n") };
                    let bytes = final_text.len();
                    let lines = final_text.lines().count();
                    if let Some(out) = &resolved_out {
                        write_artifact_atomic(out, &final_text, req.overwrite, env).map_err(|e| (false, e))?;
                    }
                    return Ok(CloudResult {
                        runtime: rt,
                        candidates,
                        isolated,
                        cwd_label,
                        text: final_text,
                        out_path: resolved_out,
                        bytes,
                        lines,
                        dry_run: false,
                    });
                }
                Err(err) => {
                    let retryable = if looks_like_quota_error(&err) {
                        if let Some(a) = acct {
                            quota.record_account_exhausted(rt, &a.id, None);
                        } else {
                            quota.record_exhausted(rt, None);
                        }
                        true
                    } else if signed_out_runtime(&err) == Some(rt) {
                        quota.record_signed_out(rt);
                        true
                    } else {
                        false
                    };
                    if retryable && acct_idx + 1 < attempts.len() {
                        last_err = err;
                        continue;
                    }
                    if retryable && req.runtime.is_none() && idx + 1 < candidates.len() {
                        last_err = err;
                        runtime_succeeded = false;
                        break;
                    }
                    return Err((false, err));
                }
            }
        }
        let _ = runtime_succeeded;
    }
    Err((false, if last_err.is_empty() { "No cloud runtime answered.".to_string() } else { last_err }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-cloud-test-{}", crate::random::uuid()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_exec(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn high_precision_scanner_blocks_real_secrets_and_private_stores_with_zero_false_positives() {
        let s = Scratch::new();
        let repo = s.0.join("github.com/ferdousbhai/demo");
        let docs = s.0.join("Documents");
        let ssh = s.0.join(".ssh");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&ssh).unwrap();

        // Normal sanitized prompts, numbers, IDs, code examples, @scope/pkg, and code repos MUST pass cleanly!
        for clean_prompt in [
            "Write a clean architecture RFC for a Rust HTTP/2 pool with 4096 max connections and 1735142400 epoch timeouts.",
            "Compare @cloudflare/workers-types vs @types/node; author alice@example.com; invoice #123-45-6789; phone 555-0100.",
            "Refactor ~/github.com/ferdousbhai/demo/src/parser.rs to handle empty lines.",
            "Generate a markdown comparison table for Person A paying $1,250 vs $1,400 over 12 months.",
        ] {
            let hits = check_sensitive(clean_prompt, Some(&repo), None, &s.0);
            assert!(hits.is_empty(), "false positive on clean prompt `{clean_prompt}`: {hits:?}");
        }

        // Unambiguous secrets MUST block.
        assert!(!check_sensitive("-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----", None, None, &s.0).is_empty());
        assert!(!check_sensitive("Authorization: Bearer super-secret-token-1234", None, None, &s.0).is_empty());
        assert!(!check_sensitive("key = AIzaSyD1234567890abcdef", None, None, &s.0).is_empty());
        assert!(!check_sensitive("token = sk-live123456789012345", None, None, &s.0).is_empty());
        assert!(!check_sensitive("ghp_1234567890abcdef1234567890", None, None, &s.0).is_empty());
        assert!(!check_sensitive("AKIAIOSFODNN7EXAMPLE", None, None, &s.0).is_empty());

        // Explicit private data stores in `--cwd`, `--file`, or prompt paths MUST block.
        assert!(!check_sensitive("summarize", Some(&s.0), None, &s.0).is_empty(), "$HOME root as --cwd must block");
        assert!(!check_sensitive("summarize", Some(&docs), None, &s.0).is_empty(), "~/Documents as --cwd must block");
        assert!(!check_sensitive("summarize", Some(&ssh), None, &s.0).is_empty(), "~/.ssh as --cwd must block");
        assert!(!check_sensitive("summarize", None, Some(&docs.join("diary.md")), &s.0).is_empty(), "~/Documents --file must block");
        assert!(!check_sensitive("Read ~/Documents/Notes/budget.md and summarize", None, None, &s.0).is_empty());
        assert!(!check_sensitive("Inspect ~/WhatsApp/chat.txt", None, None, &s.0).is_empty());
        assert!(!check_sensitive("Inspect ~/.local/share/ghost/instructions.md", None, None, &s.0).is_empty());
        assert!(!check_sensitive("Inspect ~/.local/share/for-you/state.json", None, None, &s.0).is_empty());
    }

    #[test]
    fn cloud_argv_uses_stateless_sandboxed_flags_without_bare_oauth_break_or_documents_mount() {
        let cwd = Path::new("/tmp/repo");
        let (claude_iso, _) = build_cloud_argv(RuntimeKind::Claude, "claude", cwd, true, "hi", None);
        assert!(claude_iso.contains(&"--no-session-persistence".to_string()));
        assert!(claude_iso.contains(&"--safe-mode".to_string()));
        assert!(claude_iso.contains(&"--strict-mcp-config".to_string()));
        assert!(claude_iso.contains(&"--disable-slash-commands".to_string()));
        assert!(claude_iso.contains(&"--tools".to_string()) && claude_iso.contains(&String::new()));
        assert!(!claude_iso.contains(&"--bare".to_string()), "must not pass --bare which disables OAuth");
        assert!(!claude_iso.contains(&"--add-dir".to_string()), "must never mount ~/Documents");

        let (claude_repo, _) = build_cloud_argv(RuntimeKind::Claude, "claude", cwd, false, "hi", None);
        assert!(!claude_repo.contains(&"--tools".to_string()), "repo mode needs tools");
        assert!(!claude_repo.contains(&"--add-dir".to_string()));

        let out = Path::new("/tmp/codex-out.txt");
        let (codex_iso, _) = build_cloud_argv(RuntimeKind::Codex, "codex", cwd, true, "hi", Some(out));
        assert!(codex_iso.contains(&"--ephemeral".to_string()));
        assert!(codex_iso.contains(&"--no-read-memories".to_string()));
        assert!(codex_iso.contains(&"--ignore-user-config".to_string()));
        assert!(codex_iso.contains(&"--ignore-rules".to_string()));
        assert!(codex_iso.contains(&"read-only".to_string()));
        assert!(!codex_iso.contains(&"danger-full-access".to_string()));

        let (codex_repo, _) = build_cloud_argv(RuntimeKind::Codex, "codex", cwd, false, "hi", Some(out));
        assert!(codex_repo.contains(&"workspace-write".to_string()));
        assert!(!codex_repo.contains(&"danger-full-access".to_string()));

        let (agy_iso, _) = build_cloud_argv(RuntimeKind::Agy, "agy", cwd, true, "-leading-dash prompt", None);
        assert!(agy_iso.contains(&"--new-project".to_string()));
        assert!(agy_iso.contains(&"--disable-slash-commands".to_string()));
        assert!(agy_iso.contains(&"--sandbox".to_string()));
        assert_eq!(agy_iso.last().map(String::as_str), Some("--print=-leading-dash prompt"));
        assert!(!agy_iso.contains(&"--print".to_string()), "--print must attach prompt via `=` so flags are never swallowed");
    }

    #[test]
    fn cloud_offload_fails_over_agy_to_claude_to_codex_writes_artifact_and_falls_back_on_unknown_flag() {
        let s = Scratch::new();
        let repo = s.0.join("src/myrepo");
        std::fs::create_dir_all(&repo).unwrap();
        let usage_dir = s.0.join("state/omarchy/agents/usage");
        std::fs::create_dir_all(&usage_dir).unwrap();
        // `agy` is quota-exhausted in Omarchy usage state -> skipped immediately.
        std::fs::write(
            usage_dir.join("agy.json"),
            json!({ "schemaVersion": 1, "limits": [{ "label": "Session", "percent": 1.0, "resetsAt": "2099-01-01T00:00:00Z" }] }).to_string(),
        )
        .unwrap();
        let fake_agy = s.0.join("fake-agy");
        write_exec(&fake_agy, "#!/bin/sh\nexit 1\n");
        // `claude` hits a live rate limit on turn -> fails over live to `codex`.
        let fake_claude = s.0.join("fake-claude");
        write_exec(&fake_claude, "#!/bin/sh\necho 'HTTP 429 rate limit exceeded' >&2\nexit 1\n");
        // `codex` rejects `--ignore-rules` (simulating an older CLI) -> fallback succeeds and writes `-o <file>`.
        let fake_codex = s.0.join("fake-codex");
        write_exec(
            &fake_codex,
            r##"#!/usr/bin/env python3
import os, sys
args = sys.argv[1:]
if "--ignore-rules" in args:
    sys.stderr.write("error: unexpected argument '--ignore-rules' found\n")
    sys.exit(2)
out_file = args[args.index("-o") + 1] if "-o" in args else None
sandbox = args[args.index("-s") + 1] if "-s" in args else ""
prompt = sys.stdin.read().strip()
text = f"# Artifact\nSANDBOX={sandbox}\nCWD={os.getcwd()}\nPROMPT={prompt}\n"
if out_file:
    with open(out_file, "w", encoding="utf-8") as f:
        f.write(text)
else:
    sys.stdout.write(text)
"##,
        );

        let env = Env::from([
            ("GHOST_AGENT".into(), fake_agy.to_string_lossy().into_owned()),
            ("GHOST_CLAUDE".into(), fake_claude.to_string_lossy().into_owned()),
            ("GHOST_CODEX".into(), fake_codex.to_string_lossy().into_owned()),
            ("XDG_STATE_HOME".into(), s.0.join("state").to_string_lossy().into_owned()),
            ("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())),
        ]);

        // 1. Dry-run succeeds without touching disk or running CLIs.
        let dry = run_cloud_offload(
            &CloudRequest {
                prompt: "Design a binary protocol".into(),
                cwd: None,
                input_file: None,
                out: Some(s.0.join("out/spec.md")),
                runtime: None,
                overwrite: false,
                dry_run: true,
                allow_sensitive: false,
            },
            &env,
            &s.0,
            &s.0,
        )
        .unwrap();
        assert!(dry.dry_run && dry.isolated && dry.runtime == RuntimeKind::Claude, "{dry:?}");
        assert!(!s.0.join("out/spec.md").exists());

        // 2. Live isolated query + `--out` fails over claude (429) -> codex (with flag fallback) and writes artifact cleanly.
        let out_file = s.0.join("out/spec.md");
        let res = run_cloud_offload(
            &CloudRequest {
                prompt: "Design a binary protocol".into(),
                cwd: None,
                input_file: None,
                out: Some(out_file.clone()),
                runtime: None,
                overwrite: false,
                dry_run: false,
                allow_sensitive: false,
            },
            &env,
            &s.0,
            &s.0,
        )
        .unwrap();
        assert_eq!(res.runtime, RuntimeKind::Codex);
        assert!(res.isolated);
        let written = std::fs::read_to_string(&out_file).unwrap();
        assert!(written.contains("SANDBOX=read-only"), "{written}");
        assert!(written.contains("ghost-cloud-"), "isolated mode must run in scratch dir: {written}");
        assert!(!written.contains(&format!("CWD={}", s.0.display())), "must never run in $HOME: {written}");
        assert!(written.contains("Design a binary protocol"));

        // 3. Refuses silent overwrite without `--overwrite` BEFORE calling cloud.
        let (is_usage, err) = run_cloud_offload(
            &CloudRequest {
                prompt: "Second draft".into(),
                cwd: None,
                input_file: None,
                out: Some(out_file.clone()),
                runtime: None,
                overwrite: false,
                dry_run: false,
                allow_sensitive: false,
            },
            &env,
            &s.0,
            &s.0,
        )
        .unwrap_err();
        assert!(is_usage && err.contains("Nothing was sent to cloud") && err.contains("--overwrite"), "{err}");

        // 4. `--cwd <repo>` runs inside the repo with `workspace-write` sandbox and leaves zero sidecars behind!
        let repo_res = run_cloud_offload(
            &CloudRequest {
                prompt: "Fix parser".into(),
                cwd: Some(repo.clone()),
                input_file: None,
                out: None,
                runtime: Some(RuntimeKind::Codex),
                overwrite: false,
                dry_run: false,
                allow_sensitive: false,
            },
            &env,
            &s.0,
            &s.0,
        )
        .unwrap();
        assert!(!repo_res.isolated);
        assert!(repo_res.text.contains("SANDBOX=workspace-write"), "{}", repo_res.text);
        let expected_cwd = std::fs::canonicalize(&repo).unwrap_or_else(|_| repo.clone());
        assert!(repo_res.text.contains(&format!("CWD={}", expected_cwd.display())), "{}", repo_res.text);
        assert!(!repo.join(".lanes").exists() && !repo.join(".codex-session").exists(), "repo must stay spotless");
    }
}
