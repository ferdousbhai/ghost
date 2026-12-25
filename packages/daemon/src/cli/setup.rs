//! `ghost setup`: hardware-aware onboarding for cloud subscriptions, local
//! Gemma 4 Ghost Models (`omarchy-local-ai` / SHA-256-verified `llama-server`
//! on Linux, `litert-lm` on `:9379` / `Ghost.app` LaunchAgents on macOS),
//! decision models, and clean removal (`--remove-local`).
//!
//! Runs without requiring `ghostd` to already be up so fresh installs and
//! first-run triggers work end-to-end.
use super::output::{Rendered, primary, write as write_out};
use super::{CliError, Context, EXIT_FAILURE, EXIT_SUCCESS};
use crate::env::Env;
use crate::ghosts::{self, tailscale_runner};
use crate::quota::RuntimeKind;
use crate::setup::{
    GHOST_AGENT_E2B, GHOST_AGENT_E4B, LITERT_LM_PORT, Platform, SetupPlan, SetupRequest, SetupStatus, build_plan, execute_plan, probe_setup,
};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::Path;

fn parse_cloud_csv(raw: &str) -> Result<Vec<RuntimeKind>, CliError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "none" {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for token in trimmed.split(',') {
        let rt = match token.trim() {
            "agy" | "gemini" => RuntimeKind::Agy,
            "claude" => RuntimeKind::Claude,
            "codex" | "chatgpt" | "openai" => RuntimeKind::Codex,
            other => {
                return Err(CliError::usage(format!("Unknown cloud runtime `{other}` in --cloud (expected agy, claude, codex, or none).")));
            }
        };
        if !out.contains(&rt) {
            out.push(rt);
        }
    }
    Ok(out)
}

fn read_prompt_line(reader: &mut dyn BufRead) -> Option<String> {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim().to_string()),
    }
}

fn format_status(status: &SetupStatus) -> String {
    let mut lines = Vec::new();
    lines.push("Ghost setup".to_string());
    lines.push(format!("  Hardware: {:.1} GB RAM · {} ({})", status.hardware.ram_gib, status.hardware.gpu_label, status.hardware.arch));
    lines.push(format!("  Daemon:   {}", if status.daemon_running { "running" } else { "stopped" }));

    if status.hardware.platform == Platform::MacOs {
        let litert_state = if status.litert_lm_running {
            format!("running on 127.0.0.1:{LITERT_LM_PORT}")
        } else if status.hardware.litert_lm.is_some() {
            format!("installed (stopped; 127.0.0.1:{LITERT_LM_PORT})")
        } else {
            "not installed".to_string()
        };
        lines.push(format!("  LiteRT:   {litert_state}"));
        let mut agents = Vec::new();
        if status.macos_ghostd_agent {
            agents.push("ghostd");
        }
        if status.macos_litert_agent {
            agents.push("litert-lm");
        }
        let agent_text = if agents.is_empty() { "not installed".to_string() } else { agents.join(", ") };
        lines.push(format!("  Agents:   {agent_text}"));
    }

    if let Some(remote) = &status.remote_ghost {
        lines.push(format!("  Remote:   using ghost on {remote}"));
    }

    let local_text = if !status.local_chat_models.is_empty() {
        status.local_chat_models.join(", ")
    } else if let Some(rec) = &status.recommended_chat {
        format!("none (recommended: {})", rec.summary())
    } else {
        "none (under 7 GB RAM; use cloud or tailnet)".to_string()
    };
    lines.push(format!("  Local:    {local_text}"));

    let cloud_parts: Vec<String> = status
        .cloud
        .iter()
        .map(|c| {
            let name = c.runtime.account_name().unwrap_or(c.runtime.display_name());
            if c.ready() {
                match (c.tier.as_deref(), c.remaining_percent) {
                    (Some(tier), Some(pct)) => format!("{name} ({tier}, {pct}% left)"),
                    (Some(tier), None) => format!("{name} ({tier})"),
                    (None, Some(pct)) => format!("{name} ({pct}% left)"),
                    (None, None) => format!("{name} (ready)"),
                }
            } else {
                format!("{name} ({})", c.state_label())
            }
        })
        .collect();
    lines.push(format!("  Cloud:    {}", cloud_parts.join(" · ")));

    let decision_text = if !status.local_decision_models.is_empty() {
        status.local_decision_models.join(", ")
    } else if let Some(cfg) = &status.decision_configured {
        if status.has_google_api_key { format!("{cfg} (cloud)") } else { format!("{cfg} (API key missing)") }
    } else if status.recommended_decision.local {
        format!("none (recommended: {} · {:.1} GB CPU)", status.recommended_decision.name, status.recommended_decision.download_gib)
    } else {
        format!("none (recommended: {})", status.recommended_decision.name)
    };
    lines.push(format!("  Decision: {decision_text}"));
    format!("{}\n", lines.join("\n"))
}

fn format_plan(plan: &SetupPlan) -> String {
    let mut lines = Vec::new();
    if plan.steps.is_empty() {
        lines.push("Nothing to change.".to_string());
    } else {
        lines.push("Plan:".to_string());
        for (idx, step) in plan.steps.iter().enumerate() {
            lines.push(format!("  {}. {}", idx + 1, step.describe()));
        }
        if plan.total_download_gib > 0.0 {
            lines.push(format!("  Download: ~{:.1} GB", plan.total_download_gib));
        }
        if let Some(undo) = &plan.undo {
            lines.push(format!("  Undo:     {undo}"));
        }
    }
    for note in &plan.notes {
        lines.push(format!("  Note: {note}"));
    }
    format!("{}\n", lines.join("\n"))
}

fn build_request_from_flags(ctx: &Context, status: &SetupStatus) -> Result<Option<SetupRequest>, CliError> {
    let remove_local = ctx.parsed.boolean("remove-local");
    let local_flag = ctx.parsed.boolean("local");
    let mode = ctx.parsed.string("mode").map(str::to_ascii_lowercase);
    let cloud_arg = ctx.parsed.string("cloud");
    let local_model = ctx.parsed.string("local-model").map(str::to_string);
    let decision = ctx.parsed.string("decision").map(str::to_ascii_lowercase);
    let yes = ctx.parsed.boolean("yes");
    let plan_only = ctx.parsed.boolean("plan");

    let has_explicit_target = remove_local || local_flag || mode.is_some() || cloud_arg.is_some() || local_model.is_some() || decision.is_some();

    if remove_local {
        if local_flag || mode.is_some() || cloud_arg.is_some() || local_model.is_some() || decision.is_some() {
            return Err(CliError::usage("--remove-local cannot be combined with install flags."));
        }
        return Ok(Some(SetupRequest { remove_local: true, ..Default::default() }));
    }

    if !has_explicit_target {
        if yes || plan_only {
            // Default non-interactive setup: local chat model (when hardware fits) + local decision model + daemon.
            let install_local_chat = status.recommended_chat.is_some() && status.local_chat_models.is_empty();
            let pick_decision = if !status.has_decision_model() && status.recommended_decision.local { Some("local".to_string()) } else { None };
            return Ok(Some(SetupRequest {
                cloud: Vec::new(),
                install_local_chat,
                local_model_override: None,
                decision: pick_decision,
                remove_local: false,
                ensure_daemon: true,
            }));
        }
        return Ok(None);
    }

    let mut req = SetupRequest { ensure_daemon: true, ..Default::default() };

    if let Some(m) = mode.as_deref() {
        match m {
            "both" => {
                req.install_local_chat = true;
                if decision.is_none() && !status.has_decision_model() {
                    req.decision = Some(if status.recommended_decision.local { "local" } else { "google" }.to_string());
                }
                if cloud_arg.is_none() && !status.cloud.iter().any(|c| c.ready()) {
                    req.cloud = vec![RuntimeKind::Agy];
                }
            }
            "cloud" => {
                if cloud_arg.is_none() && !status.cloud.iter().any(|c| c.ready()) {
                    req.cloud = vec![RuntimeKind::Agy];
                }
            }
            "local" => {
                req.install_local_chat = true;
                if decision.is_none() && !status.has_decision_model() && status.recommended_decision.local {
                    req.decision = Some("local".to_string());
                }
            }
            other => return Err(CliError::usage(format!("Unknown --mode `{other}` (expected both, cloud, or local)."))),
        }
    }

    if let Some(csv) = cloud_arg {
        req.cloud = parse_cloud_csv(csv)?;
    }
    if local_flag || local_model.is_some() {
        req.install_local_chat = true;
        req.local_model_override = local_model;
        if decision.is_none() && mode.is_none() && cloud_arg.is_none() && !status.has_decision_model() && status.recommended_decision.local {
            req.decision = Some("local".to_string());
        }
    }
    if let Some(dec) = decision {
        match dec.as_str() {
            "local" | "google" | "none" => req.decision = Some(dec),
            other => return Err(CliError::usage(format!("Unknown --decision `{other}` (expected local, google, or none)."))),
        }
    }
    Ok(Some(req))
}

enum WizardOutcome {
    Plan(SetupRequest),
    UsedTailnet,
    Cancelled,
}

fn run_interactive_wizard(
    env: &Env,
    home: &Path,
    out: &mut dyn Write,
    reader: &mut dyn BufRead,
    status: &SetupStatus,
) -> Result<WizardOutcome, CliError> {
    write_out(out, &format_status(status));
    write_out(out, "\nHow should Ghost answer?\n");
    write_out(out, "  1) Cloud subscription + local model (Recommended)\n");
    write_out(out, "  2) Cloud subscription only (Gemini, Claude, or ChatGPT)\n");
    write_out(out, "  3) Local model only (private, works offline)\n");
    write_out(out, "  4) Use a ghost on another machine (tailnet)\n");
    write_out(out, "Choice [1]: ");

    let choice = match read_prompt_line(reader) {
        Some(s) if s.is_empty() => "1".to_string(),
        Some(s) => s,
        None => return Ok(WizardOutcome::Cancelled),
    };

    if choice == "4" {
        match ghosts::others(env, home, &tailscale_runner(env.clone())) {
            Ok(others) if !others.is_empty() => {
                write_out(out, "\nGhosts on your tailnet:\n");
                for (i, g) in others.iter().enumerate() {
                    write_out(out, &format!("  {}) {}\n", i + 1, g.machine));
                }
                write_out(out, "Pick a number (or Enter to cancel): ");
                if let Some(pick) = read_prompt_line(reader)
                    && let Ok(n) = pick.parse::<usize>()
                    && let Some(chosen) = n.checked_sub(1).and_then(|idx| others.get(idx))
                    && let Some(addr) = chosen.address.as_ref()
                {
                    let msg = ghosts::use_ghost(env, home, Some(addr))?;
                    write_out(out, &format!("{msg}\n"));
                    return Ok(WizardOutcome::UsedTailnet);
                }
                return Ok(WizardOutcome::Cancelled);
            }
            Ok(_) => {
                write_out(out, "No other ghost answered on your tailnet. Run `ghost use <machine>` once one is online.\n");
                return Ok(WizardOutcome::UsedTailnet);
            }
            Err(problem) => {
                write_out(out, &format!("{}. Run `ghost use <machine>` once Tailscale is ready.\n", problem.clause()));
                return Ok(WizardOutcome::UsedTailnet);
            }
        }
    }

    let want_cloud = matches!(choice.as_str(), "1" | "2");
    let want_local = matches!(choice.as_str(), "1" | "3");
    if !want_cloud && !want_local {
        return Err(CliError::usage(format!("Invalid choice `{choice}` (pick 1, 2, 3, or 4).")));
    }

    let mut req = SetupRequest { ensure_daemon: true, ..Default::default() };

    if want_cloud {
        let ready_names: Vec<&str> =
            status.cloud.iter().filter(|c| c.ready()).map(|c| c.runtime.account_name().unwrap_or(c.runtime.display_name())).collect();
        write_out(out, "\nCloud subscriptions:\n");
        for (i, c) in status.cloud.iter().enumerate() {
            let name = c.runtime.account_name().unwrap_or(c.runtime.display_name());
            write_out(out, &format!("  {}) {name} [{}]\n", i + 1, c.state_label()));
        }
        let default_hint = if ready_names.is_empty() { "1" } else { "skip" };
        write_out(out, &format!("Sign in (e.g. 1, 1,2, or skip) [{default_hint}]: "));
        let picked = match read_prompt_line(reader) {
            Some(s) if s.is_empty() => default_hint.to_string(),
            Some(s) => s.to_ascii_lowercase(),
            None => return Ok(WizardOutcome::Cancelled),
        };
        if picked != "skip" && picked != "none" && picked != "n" {
            for tok in picked.split(',') {
                let rt = match tok.trim() {
                    "1" | "agy" | "gemini" => Some(RuntimeKind::Agy),
                    "2" | "claude" => Some(RuntimeKind::Claude),
                    "3" | "codex" | "chatgpt" => Some(RuntimeKind::Codex),
                    _ => None,
                };
                if let Some(rt) = rt
                    && !req.cloud.contains(&rt)
                {
                    req.cloud.push(rt);
                }
            }
        }
    }

    if want_local {
        if !status.local_chat_models.is_empty() {
            write_out(out, &format!("\nLocal model already ready ({}). Keep as-is? [Y/n]: ", status.local_chat_models.join(", ")));
            let keep = read_prompt_line(reader).unwrap_or_default().to_ascii_lowercase();
            if keep == "n" || keep == "no" {
                req.install_local_chat = true;
            }
        } else if let Some(rec) = &status.recommended_chat {
            if rec.id == GHOST_AGENT_E4B.id {
                write_out(
                    out,
                    &format!(
                        "\nLocal model:\n  1) {} (Recommended)\n  2) {} · {:.1} GB (smaller, faster)\n  3) Skip\nChoice [1]: ",
                        rec.summary(),
                        GHOST_AGENT_E2B.name,
                        GHOST_AGENT_E2B.download_gib
                    ),
                );
                let pick = read_prompt_line(reader).unwrap_or_default();
                match pick.as_str() {
                    "" | "1" => {
                        req.install_local_chat = true;
                    }
                    "2" => {
                        req.install_local_chat = true;
                        req.local_model_override = Some(GHOST_AGENT_E2B.id.to_string());
                    }
                    _ => {}
                }
            } else {
                write_out(out, &format!("\nDownload {}? [Y/n]: ", rec.summary()));
                let ans = read_prompt_line(reader).unwrap_or_default().to_ascii_lowercase();
                if ans.is_empty() || ans == "y" || ans == "yes" {
                    req.install_local_chat = true;
                }
            }
        } else {
            write_out(out, &format!("\nThis machine has {:.1} GB RAM (under 7 GB); skipping local chat model.\n", status.hardware.ram_gib));
        }
    }

    if !status.has_decision_model() {
        write_out(out, "\nDecision model (routes threads and blocks prompt injection):\n");
        if status.recommended_decision.local {
            write_out(
                out,
                &format!(
                    "  1) {} · {:.1} GB CPU, private (Recommended)\n  2) Gemini Decision 2 · cloud, zero download\n  3) Skip\nChoice [1]: ",
                    status.recommended_decision.name, status.recommended_decision.download_gib
                ),
            );
            let pick = read_prompt_line(reader).unwrap_or_default();
            req.decision = match pick.as_str() {
                "" | "1" => Some("local".to_string()),
                "2" => Some("google".to_string()),
                _ => Some("none".to_string()),
            };
        } else {
            write_out(out, "  1) Gemini Decision 2 · cloud, zero download\n  2) Skip\nChoice [1]: ");
            let pick = read_prompt_line(reader).unwrap_or_default();
            req.decision = match pick.as_str() {
                "" | "1" => Some("google".to_string()),
                _ => Some("none".to_string()),
            };
        }
    }

    Ok(WizardOutcome::Plan(req))
}

fn confirm(out: &mut dyn Write, reader: &mut dyn BufRead, prompt: &str, default_yes: bool) -> bool {
    write_out(out, prompt);
    let Some(ans) = read_prompt_line(reader) else {
        return false;
    };
    let lower = ans.to_ascii_lowercase();
    if lower.is_empty() { default_yes } else { lower == "y" || lower == "yes" }
}

pub(crate) fn setup_command(ctx: &mut Context) -> Result<i32, CliError> {
    let env = ctx.runtime.env.clone();
    let home = ctx.runtime.home.to_path_buf();
    let status = probe_setup(&env, &home);

    if ctx.parsed.boolean("status") {
        let body = status.to_json();
        let text = format_status(&status);
        ctx.emit(&body, || primary(text));
        return Ok(EXIT_SUCCESS);
    }

    let json_mode = ctx.parsed.boolean("json");
    let plan_only = ctx.parsed.boolean("plan");
    let yes = ctx.parsed.boolean("yes");
    let interactive_tty = ctx.runtime.stdin.is_tty && ctx.runtime.stdout_is_tty && !json_mode;

    let req_from_flags = build_request_from_flags(ctx, &status)?;
    let mut stdin_reader = std::io::BufReader::new(&mut ctx.runtime.stdin.reader);

    let req = match req_from_flags {
        Some(req) => req,
        None => {
            if !interactive_tty {
                return Err(CliError::usage("`ghost setup` needs a terminal for interactive setup, or pass --status, --plan, or --yes."));
            }
            match run_interactive_wizard(&env, &home, &mut *ctx.runtime.stdout, &mut stdin_reader, &status)? {
                WizardOutcome::Plan(req) => req,
                WizardOutcome::UsedTailnet | WizardOutcome::Cancelled => return Ok(EXIT_SUCCESS),
            }
        }
    };

    let plan = build_plan(&status, &req, &env, &home).map_err(CliError::failure)?;

    if plan_only {
        drop(stdin_reader);
        let body = json!({ "status": status.to_json(), "plan": plan.to_json() });
        let text = format_plan(&plan);
        ctx.emit(&body, || primary(text));
        return Ok(EXIT_SUCCESS);
    }

    if plan.steps.is_empty() {
        drop(stdin_reader);
        let body = json!({ "status": status.to_json(), "plan": plan.to_json(), "outcome": { "completed": [], "skipped": [], "nextSteps": [] } });
        let text = format_plan(&plan);
        ctx.emit(&body, || Rendered::Secondary(text));
        return Ok(EXIT_SUCCESS);
    }

    if !yes {
        if !interactive_tty {
            return Err(CliError::usage("Pass --yes to execute non-interactively, or --plan to preview."));
        }
        write_out(&mut *ctx.runtime.stdout, &format!("\n{}", format_plan(&plan)));
        let (prompt, default_yes) = if req.remove_local { ("Remove these? [y/N]: ", false) } else { ("Proceed? [Y/n]: ", true) };
        if !confirm(&mut *ctx.runtime.stdout, &mut stdin_reader, prompt, default_yes) {
            write_out(&mut *ctx.runtime.stdout, "Cancelled.\n");
            return Ok(EXIT_SUCCESS);
        }
    }
    drop(stdin_reader);

    let outcome = match execute_plan(&plan, &status, &env, &home, interactive_tty, ctx.runtime.stdout) {
        Ok(outcome) => outcome,
        Err(err) => {
            if json_mode {
                let body = json!({ "ok": false, "error": err, "plan": plan.to_json() });
                ctx.emit(&body, || primary(String::new()));
                return Ok(EXIT_FAILURE);
            }
            return Err(CliError::failure(err));
        }
    };

    let after = probe_setup(&env, &home);
    let body: Value = json!({
        "ok": true,
        "plan": plan.to_json(),
        "outcome": outcome.to_json(),
        "status": after.to_json(),
    });
    let mut lines = Vec::new();
    for item in &outcome.completed {
        lines.push(format!("Done: {item}"));
    }
    for item in &outcome.skipped {
        lines.push(format!("Skipped: {item}"));
    }
    for next in &outcome.next_steps {
        lines.push(format!("Next: {next}"));
    }
    if !req.remove_local && after.has_conversational_model() {
        lines.push("Ready. Summon Ghost from the bar or run: ghost say \"hello\"".to_string());
    }
    let rendered = format!("{}\n", lines.join("\n"));
    ctx.emit(&body, || Rendered::Secondary(rendered));
    Ok(EXIT_SUCCESS)
}
