//! `ghost account`: list, switch, add, and remove multi-account subscriptions
//! and pure-Rust API-key accounts across providers.
use super::output::{Rendered, table};
use super::{CliError, Context, EXIT_SUCCESS};
use crate::accounts::{
    API_PRESETS, ApiAccount, ApiProtocol, SaveApiAccountInput, SaveSubAccountInput, api_preset, find_api_account, find_sub_account,
    is_valid_account_id, list_api_accounts, list_sub_accounts, prepare_ghost_sub_home, remove_api_account, remove_ghost_sub_account, resolve_api_key,
    save_api_account, save_ghost_sub_account, slugify_account_id,
};
use crate::cli::commands::answers;
use crate::env::which;
use crate::quota::RuntimeKind;
use crate::xdg::expand_home;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::Command;

fn read_secret_from_reader(reader: &mut dyn Read) -> Result<String, CliError> {
    let mut raw = String::new();
    reader.read_to_string(&mut raw).map_err(|e| CliError::failure(format!("Could not read API key from stdin: {e}")))?;
    let trimmed = raw.lines().next().unwrap_or("").trim().to_string();
    if trimmed.is_empty() {
        return Err(CliError::usage("API key was empty."));
    }
    Ok(trimmed)
}

fn read_prompt_line(reader: &mut dyn BufRead, out: &mut dyn Write, prompt: &str) -> Result<String, CliError> {
    let _ = write!(out, "{prompt}");
    let _ = out.flush();
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| CliError::failure(format!("Failed reading input: {e}")))?;
    Ok(line.trim().to_string())
}

/// Read one line from `/dev/tty` with terminal echo temporarily disabled via `libc::termios`.
fn read_secret_tty(prompt: &str, out: &mut dyn Write) -> Result<String, CliError> {
    use std::fs::OpenOptions;
    use std::os::unix::io::AsRawFd;

    let _ = write!(out, "{prompt}");
    let _ = out.flush();
    let tty = OpenOptions::new()
        .read(true)
        .open("/dev/tty")
        .map_err(|e| CliError::failure(format!("Cannot open terminal for secret prompt: {e} (use --key-stdin or --key-file)")))?;
    let fd = tty.as_raw_fd();
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    let has_termios = unsafe { libc::tcgetattr(fd, &mut orig) } == 0;
    if has_termios {
        let mut noecho = orig;
        noecho.c_lflag &= !libc::ECHO;
        let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &noecho) };
    }
    let mut line = String::new();
    let read_res = BufReader::new(&tty).read_line(&mut line);
    if has_termios {
        let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &orig) };
    }
    let _ = writeln!(out);
    let _ = out.flush();
    read_res.map_err(|e| CliError::failure(format!("Failed reading API key: {e}")))?;
    let trimmed = line.trim().to_string();
    if trimmed.is_empty() {
        return Err(CliError::usage("API key was empty."));
    }
    Ok(trimmed)
}

fn format_account_status(a: &Value) -> String {
    let mut tags = Vec::new();
    if a["active"] == true {
        tags.push("active".to_string());
    }
    let auth = a["auth"].as_str().unwrap_or("");
    if a["available"] != true {
        if auth == "api" {
            tags.push("key missing".to_string());
        } else {
            tags.push("not installed".to_string());
        }
    } else if a["signedOut"] == true {
        tags.push("signed out".to_string());
    } else if a["exhausted"] == true {
        tags.push("0% left".to_string());
    } else if let Some(pct) = a["remainingPercent"].as_u64() {
        tags.push(format!("{pct}% left"));
    } else if auth == "api" {
        if let Some(m) = a["defaultModel"].as_str().filter(|s| !s.is_empty()) {
            tags.push(format!("ready ({m})"));
        } else {
            tags.push("ready".to_string());
        }
    } else {
        tags.push("ready".to_string());
    }
    if let Some(plan) = a["plan"].as_str().filter(|s| !s.is_empty()) {
        tags.push(plan.to_string());
    }
    if let Some(email) = a["email"].as_str().filter(|s| !s.is_empty()) {
        tags.push(email.to_string());
    }
    tags.join(" · ")
}

fn account_list(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() > 1 {
        return Err(CliError::usage("ghost account list takes no extra arguments."));
    }
    let body = match ctx.request("GET", "/api/accounts", None) {
        Ok(resp) => resp,
        Err(_) => {
            // Allow inspecting local accounts even while ghostd is stopped.
            let mut items = Vec::new();
            for rt in [RuntimeKind::Agy, RuntimeKind::Claude, RuntimeKind::Codex] {
                for sub in list_sub_accounts(ctx.runtime.env, ctx.runtime.home, rt) {
                    items.push(json!({
                        "target": sub.target(),
                        "id": sub.id,
                        "provider": rt.as_str(),
                        "label": sub.label,
                        "auth": "sub",
                        "email": sub.email,
                        "plan": sub.plan,
                        "available": true,
                        "active": false,
                        "exhausted": false,
                        "signedOut": false,
                    }));
                }
            }
            for api in list_api_accounts(ctx.runtime.env, ctx.runtime.home) {
                let has_key = resolve_api_key(ctx.runtime.env, ctx.runtime.home, &api).is_some();
                items.push(json!({
                    "target": api.target(),
                    "id": api.id,
                    "provider": api.provider,
                    "label": api.label,
                    "auth": "api",
                    "protocol": api.protocol.as_str(),
                    "baseUrl": api.base_url,
                    "defaultModel": api.default_model,
                    "available": has_key,
                    "active": false,
                    "exhausted": false,
                    "signedOut": !has_key,
                }));
            }
            json!({ "accounts": items })
        }
    };
    ctx.emit(&body, || {
        let list = body["accounts"].as_array().map(Vec::as_slice).unwrap_or_default();
        if list.is_empty() {
            return Rendered::Both {
                human: "No accounts configured. Run `ghost account add <provider>` to add a subscription or API key.\n".to_string(),
                quiet: String::new(),
            };
        }
        let rows: Vec<Vec<String>> = list
            .iter()
            .map(|a| {
                vec![
                    a["target"].as_str().unwrap_or("").to_string(),
                    a["provider"].as_str().unwrap_or("").to_string(),
                    a["auth"].as_str().unwrap_or("").to_string(),
                    a["label"].as_str().unwrap_or("").to_string(),
                    format_account_status(a),
                ]
            })
            .collect();
        let quiet: String = list.iter().filter_map(|a| a["target"].as_str()).map(|t| format!("{t}\n")).collect();
        Rendered::Both { human: format!("{}\n", table(&rows, Some(&["TARGET", "PROVIDER", "AUTH", "LABEL", "STATUS"]))), quiet }
    });
    Ok(EXIT_SUCCESS)
}

fn account_use(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() != 2 {
        return Err(CliError::usage(
            "Usage: ghost account use <target> (e.g. default, local, claude@summonghost, codex@work, api:anthropic, api:gemini/gemini-2.5-pro)",
        ));
    }
    let target = ctx.parsed.positionals[1].trim().to_string();
    if crate::config::model_choice(&target).is_none() {
        return Err(CliError::usage(format!("Invalid account or model target \"{target}\".")));
    }
    let body = ctx.request("PUT", "/api/ghost/model", Some(&json!({ "model": target })))?;
    let machine = ctx.client()?.machine().map(str::to_string);
    let sentence = format!("{}\n", answers(&body["model"], machine.as_deref()));
    ctx.emit(&body, || Rendered::Secondary(sentence));
    Ok(EXIT_SUCCESS)
}

fn account_add(ctx: &mut Context) -> Result<i32, CliError> {
    let api_flag = ctx.parsed.boolean("api");
    let key_stdin = ctx.parsed.boolean("key-stdin");
    let key_file = ctx.parsed.string("key-file").map(str::to_string);
    let key_env = ctx.parsed.string("key-env").map(str::to_string);
    let mut base_url = ctx.parsed.string("base-url").map(str::to_string);
    let mut protocol_str = ctx.parsed.string("protocol").map(str::to_string);
    let mut model = ctx.parsed.string("model").map(str::to_string);
    let explicit_id = ctx.parsed.string("id").map(str::to_string);
    let no_verify = ctx.parsed.boolean("no-verify");

    if ctx.parsed.positionals.len() > 3 {
        return Err(CliError::usage("ghost account add accepts at most <provider> [label]."));
    }

    let mut provider_raw = ctx.parsed.positionals.get(1).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let mut label = ctx.parsed.positionals.get(2).map(|s| s.trim().to_string()).unwrap_or_default();
    let mut prompted_key: Option<String> = None;

    if provider_raw.is_none() {
        if !api_flag || !ctx.runtime.stdin.is_tty {
            return Err(CliError::usage(
                "Usage: ghost account add <provider> [label] [--api] [--key-stdin | --key-file <path> | --key-env <VAR>] [--base-url <url>] [--protocol openai|anthropic] [--model <id>]",
            ));
        }
        let mut reader = BufReader::new(&mut *ctx.runtime.stdin.reader);
        let _ = writeln!(ctx.runtime.stderr, "Add API key");
        for (idx, preset) in API_PRESETS.iter().enumerate() {
            let _ = writeln!(ctx.runtime.stderr, "  {}. {}", idx + 1, preset.label);
        }
        let chosen = read_prompt_line(&mut reader, ctx.runtime.stderr, &format!("Provider [1-{} or name]: ", API_PRESETS.len()))?;
        if chosen.is_empty() {
            return Err(CliError::usage("No provider selected."));
        }
        let resolved_provider = if let Ok(num) = chosen.parse::<usize>()
            && (1..=API_PRESETS.len()).contains(&num)
        {
            API_PRESETS[num - 1].provider.to_string()
        } else {
            chosen.to_ascii_lowercase()
        };
        if resolved_provider == "custom" {
            if base_url.is_none() {
                let url = read_prompt_line(&mut reader, ctx.runtime.stderr, "Base URL (https://...): ")?;
                if !url.is_empty() {
                    base_url = Some(url);
                }
            }
            if protocol_str.is_none() {
                let proto = read_prompt_line(&mut reader, ctx.runtime.stderr, "Protocol [openai/anthropic] (openai): ")?;
                if !proto.is_empty() {
                    protocol_str = Some(proto);
                }
            }
        }
        if label.is_empty() {
            label = read_prompt_line(&mut reader, ctx.runtime.stderr, "Label (optional): ")?;
        }
        if model.is_none() {
            let def_model = read_prompt_line(&mut reader, ctx.runtime.stderr, "Default model (optional): ")?;
            if !def_model.is_empty() {
                model = Some(def_model);
            }
        }
        if !key_stdin && key_file.is_none() && key_env.is_none() {
            let preset_name = api_preset(&resolved_provider).map_or(resolved_provider.as_str(), |p| p.label);
            let secret = if cfg!(not(test)) {
                read_secret_tty(&format!("{preset_name} key (hidden): "), ctx.runtime.stderr)?
            } else {
                let line = read_prompt_line(&mut reader, ctx.runtime.stderr, &format!("{preset_name} key (hidden): "))?;
                if line.is_empty() {
                    return Err(CliError::usage("API key was empty."));
                }
                line
            };
            prompted_key = Some(secret);
        }
        provider_raw = Some(resolved_provider);
    }

    let provider_raw = provider_raw.unwrap();

    let sub_rt = match provider_raw.to_ascii_lowercase().as_str() {
        "agy" | "gemini" if !api_flag && key_file.is_none() && key_env.is_none() && !key_stdin && base_url.is_none() && protocol_str.is_none() => {
            if provider_raw.eq_ignore_ascii_case("agy") {
                Some(RuntimeKind::Agy)
            } else {
                None
            }
        }
        "claude" if !api_flag && key_file.is_none() && key_env.is_none() && !key_stdin && base_url.is_none() && protocol_str.is_none() => {
            Some(RuntimeKind::Claude)
        }
        "codex" if !api_flag && key_file.is_none() && key_env.is_none() && !key_stdin && base_url.is_none() && protocol_str.is_none() => {
            Some(RuntimeKind::Codex)
        }
        _ => None,
    };

    if let Some(rt) = sub_rt {
        return account_add_subscription(ctx, rt, &label, explicit_id.as_deref());
    }

    // API-key account flow (pure-Rust HTTP client).
    let mut key_sources = 0usize;
    if key_stdin {
        key_sources += 1;
    }
    if key_file.is_some() {
        key_sources += 1;
    }
    if key_env.is_some() {
        key_sources += 1;
    }
    if key_sources > 1 {
        return Err(CliError::usage("Use only one of --key-stdin, --key-file, or --key-env."));
    }

    let api_key: Option<String> = if let Some(secret) = prompted_key {
        Some(secret)
    } else if key_stdin {
        Some(read_secret_from_reader(&mut *ctx.runtime.stdin.reader)?)
    } else if let Some(path_raw) = &key_file {
        let path = expand_home(path_raw, ctx.runtime.home);
        let text = std::fs::read_to_string(&path).map_err(|e| CliError::failure(format!("Cannot read {}: {e}", path.display())))?;
        let trimmed = text.lines().next().unwrap_or("").trim().to_string();
        if trimmed.is_empty() {
            return Err(CliError::usage(format!("Key file {} is empty.", path.display())));
        }
        Some(trimmed)
    } else if key_env.is_some() {
        None
    } else if !ctx.runtime.stdin.is_tty || cfg!(test) {
        Some(read_secret_from_reader(&mut *ctx.runtime.stdin.reader)?)
    } else {
        let preset_name = api_preset(&provider_raw).map_or(provider_raw.as_str(), |p| p.label);
        Some(read_secret_tty(&format!("{preset_name} key (hidden): "), ctx.runtime.stderr)?)
    };

    let protocol = match protocol_str.as_deref() {
        Some(raw) => Some(ApiProtocol::parse(raw).ok_or_else(|| CliError::usage("--protocol must be `openai` or `anthropic`."))?),
        None => None,
    };

    let mut payload = serde_json::Map::new();
    payload.insert("provider".to_string(), json!(provider_raw));
    if !label.is_empty() {
        payload.insert("label".to_string(), json!(label));
    }
    if let Some(id) = &explicit_id {
        payload.insert("id".to_string(), json!(id));
    }
    if let Some(p) = protocol {
        payload.insert("protocol".to_string(), json!(p.as_str()));
    }
    if let Some(u) = &base_url {
        payload.insert("baseUrl".to_string(), json!(u));
    }
    if let Some(m) = &model {
        payload.insert("defaultModel".to_string(), json!(m));
    }
    if let Some(ev) = &key_env {
        payload.insert("envVar".to_string(), json!(ev));
    }
    if let Some(k) = &api_key {
        payload.insert("apiKey".to_string(), json!(k));
    }
    payload.insert("verify".to_string(), json!(!no_verify));

    // Prefer saving through the running daemon (works locally and over Tailscale); fall back to local disk when stopped.
    let body = match ctx.request("POST", "/api/accounts/api", Some(&Value::Object(payload))) {
        Ok(resp) => resp,
        Err(err) if err.exit_code == super::EXIT_UNREACHABLE && ctx.client().ok().and_then(|c| c.machine()).is_none() => {
            if !no_verify {
                let preset = api_preset(&provider_raw);
                let probe_proto = protocol.or_else(|| preset.map(|p| p.protocol)).unwrap_or(ApiProtocol::OpenAi);
                let probe_url = base_url
                    .clone()
                    .or_else(|| preset.map(|p| p.base_url.to_string()).filter(|s| !s.is_empty()))
                    .ok_or_else(|| CliError::usage("Custom API providers require --base-url."))?;
                let probe_acct = ApiAccount {
                    id: explicit_id.clone().unwrap_or_else(|| slugify_account_id(&provider_raw)),
                    label: if label.is_empty() { provider_raw.clone() } else { label.clone() },
                    provider: provider_raw.clone(),
                    protocol: probe_proto,
                    base_url: probe_url,
                    default_model: model.clone(),
                    context: None,
                    env_var: key_env.clone(),
                };
                let probe_key = api_key
                    .clone()
                    .or_else(|| resolve_api_key(ctx.runtime.env, ctx.runtime.home, &probe_acct))
                    .ok_or_else(|| CliError::usage("Provide an API key or set the referenced environment variable."))?;
                crate::api_turn::fetch_account_models(&probe_acct, &probe_key).map_err(CliError::failure)?;
            }
            let saved = save_api_account(
                ctx.runtime.env,
                ctx.runtime.home,
                SaveApiAccountInput {
                    id: explicit_id,
                    label,
                    provider: provider_raw,
                    protocol,
                    base_url,
                    default_model: model,
                    context: None,
                    env_var: key_env,
                    api_key,
                },
            )
            .map_err(CliError::usage)?;
            json!({
                "account": {
                    "target": saved.target(),
                    "id": saved.id,
                    "label": saved.label,
                    "provider": saved.provider,
                    "auth": "api",
                    "protocol": saved.protocol.as_str(),
                    "baseUrl": saved.base_url,
                    "defaultModel": saved.default_model,
                }
            })
        }
        Err(err) => return Err(err),
    };

    let target = body["account"]["target"].as_str().unwrap_or("").to_string();
    let shown_label = body["account"]["label"].as_str().unwrap_or(&target).to_string();
    ctx.emit(&body, || Rendered::Both {
        human: format!("Saved API account {shown_label} ({target}). Switch to it with `ghost model {target}`.\n"),
        quiet: format!("{target}\n"),
    });
    Ok(EXIT_SUCCESS)
}

fn account_add_subscription(ctx: &mut Context, rt: RuntimeKind, label: &str, explicit_id: Option<&str>) -> Result<i32, CliError> {
    if ctx.client().ok().and_then(|c| c.machine()).is_some() {
        return Err(CliError::usage("Subscription sign-in runs interactively on that machine; run `ghost account add` there."));
    }
    // On Omarchy, delegate directly to `omarchy agent account add` so Omarchy and Ghost share one sign-in.
    if let Some(omarchy) = which("omarchy", ctx.runtime.env) {
        let mut cmd = Command::new(omarchy);
        cmd.args(["agent", "account", "add", rt.as_str()]);
        if !label.is_empty() {
            cmd.arg(label);
        }
        cmd.env_clear().envs(ctx.runtime.env);
        let status = cmd.status().map_err(|e| CliError::failure(format!("Could not run `omarchy agent account add`: {e}")))?;
        if !status.success() {
            return Err(CliError::failure(format!("`omarchy agent account add {}` exited with {}.", rt.as_str(), status.code().unwrap_or(1))));
        }
        let _ = ctx.request("GET", "/api/accounts", None);
        let body = json!({ "provider": rt.as_str(), "auth": "sub", "delegated": "omarchy" });
        ctx.emit(&body, || Rendered::Secondary(format!("Updated {} subscription accounts via Omarchy.\n", rt.display_name())));
        return Ok(EXIT_SUCCESS);
    }

    // Non-Omarchy / macOS host: create an isolated Ghost-managed account home and launch the CLI's own login.
    let existing = list_sub_accounts(ctx.runtime.env, ctx.runtime.home, rt);
    let chosen_label = if label.is_empty() { format!("Account {}", existing.len() + 1) } else { label.to_string() };
    let id = match explicit_id {
        Some(raw) => {
            if !is_valid_account_id(raw) {
                return Err(CliError::usage(format!("Invalid account id \"{raw}\".")));
            }
            raw.to_string()
        }
        None => {
            let base = slugify_account_id(&chosen_label);
            if existing.iter().any(|a| a.id == base) {
                let mut n = 2usize;
                loop {
                    let cand = format!("{base}-{n}");
                    if !existing.iter().any(|a| a.id == cand) {
                        break cand;
                    }
                    n += 1;
                }
            } else {
                base
            }
        }
    };
    let bin = match rt {
        RuntimeKind::Claude => crate::claude_turn::find_claude(ctx.runtime.env),
        RuntimeKind::Codex => crate::codex_turn::find_codex(ctx.runtime.env),
        RuntimeKind::Agy => crate::agy_turn::find_agent(ctx.runtime.env),
        RuntimeKind::Local => None,
    }
    .ok_or_else(|| CliError::failure(format!("`{}` is not installed on this machine.", rt.as_str())))?;

    let home_dir = prepare_ghost_sub_home(ctx.runtime.env, ctx.runtime.home, rt, &id).map_err(CliError::failure)?;
    let mut login_env = ctx.runtime.env.clone();
    crate::accounts::apply_sub_account_env(rt, Some(&home_dir), &mut login_env);

    let mut cmd = Command::new(&bin);
    match rt {
        RuntimeKind::Claude => {
            cmd.args(["auth", "login"]);
        }
        RuntimeKind::Codex => {
            cmd.arg("login");
        }
        RuntimeKind::Agy => {
            cmd.arg("login");
        }
        RuntimeKind::Local => {}
    }
    cmd.env_clear().envs(&login_env);
    let status = cmd.status().map_err(|e| CliError::failure(format!("Could not run `{}` login: {e}", rt.as_str())))?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&home_dir);
        return Err(CliError::failure(format!("{} sign-in did not finish.", rt.display_name())));
    }
    let saved = save_ghost_sub_account(
        ctx.runtime.env,
        ctx.runtime.home,
        SaveSubAccountInput { runtime: rt, id: &id, label: &chosen_label, account_home: &home_dir, email: None, plan: None },
    )
    .map_err(CliError::failure)?;
    let _ = ctx.request("GET", "/api/accounts", None);
    let target = saved.target();
    let body = json!({ "account": { "target": target, "id": saved.id, "label": saved.label, "provider": rt.as_str(), "auth": "sub" } });
    ctx.emit(&body, || Rendered::Both {
        human: format!("Added {} subscription account {} ({target}). Switch with `ghost model {target}`.\n", rt.display_name(), saved.label),
        quiet: format!("{target}\n"),
    });
    Ok(EXIT_SUCCESS)
}

fn account_remove(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() != 2 {
        return Err(CliError::usage("Usage: ghost account remove <api:<id>|<id>|<rt>@<id>> --yes"));
    }
    if !ctx.parsed.boolean("yes") {
        return Err(CliError::usage("Nothing was removed: `ghost account remove` requires --yes."));
    }
    let raw = ctx.parsed.positionals[1].trim().to_string();
    if let Some((rt_str, aid)) = raw.split_once('@')
        && let Some(rt) = RuntimeKind::parse(rt_str).filter(|r| r.is_cloud())
    {
        if let Some(sub) = find_sub_account(ctx.runtime.env, ctx.runtime.home, rt, aid)
            && sub.omarchy_managed
        {
            return Err(CliError::usage(format!(
                "{} is managed by Omarchy. Remove it with: omarchy agent account remove {} {}",
                sub.target(),
                rt.as_str(),
                sub.id
            )));
        }
        let removed = remove_ghost_sub_account(ctx.runtime.env, ctx.runtime.home, rt, aid).map_err(CliError::failure)?;
        if !removed {
            return Err(CliError::failure(format!("No Ghost-managed {} account named \"{aid}\".", rt.display_name())));
        }
        let _ = ctx.request("GET", "/api/accounts", None);
        let body = json!({ "removed": raw });
        ctx.emit(&body, || Rendered::Secondary(format!("Removed {raw}.\n")));
        return Ok(EXIT_SUCCESS);
    }

    let id = raw.strip_prefix("api:").unwrap_or(&raw).to_string();
    if !is_valid_account_id(&id) {
        return Err(CliError::usage(format!("Invalid account id \"{raw}\".")));
    }
    let body = match ctx.request("DELETE", &format!("/api/accounts/api/{id}"), None) {
        Ok(resp) => resp,
        Err(err) if err.exit_code == super::EXIT_UNREACHABLE && ctx.client().ok().and_then(|c| c.machine()).is_none() => {
            if find_api_account(ctx.runtime.env, ctx.runtime.home, &id).is_none() {
                return Err(CliError::failure(format!("No API account named \"{id}\".")));
            }
            remove_api_account(ctx.runtime.env, ctx.runtime.home, &id).map_err(CliError::failure)?;
            json!({ "removed": id })
        }
        Err(err) => return Err(err),
    };
    ctx.emit(&body, || Rendered::Secondary(format!("Removed API account api:{id}.\n")));
    Ok(EXIT_SUCCESS)
}

pub fn account_command(ctx: &mut Context) -> Result<i32, CliError> {
    let action = ctx.parsed.positionals.first().map(String::as_str).unwrap_or("list");
    match action {
        "list" => account_list(ctx),
        "use" => account_use(ctx),
        "add" => account_add(ctx),
        "remove" | "rm" | "delete" => account_remove(ctx),
        other => Err(CliError::usage(format!(
            "Unknown `ghost account` action \"{other}\". Try: ghost account list, ghost account use <target>, ghost account add <provider>, or ghost account remove <id> --yes"
        ))),
    }
}
