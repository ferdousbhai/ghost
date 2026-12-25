//! `ghost decide`: inspect or choose the decision model (`ghost decide model ...`),
//! and audit/export lane-routing decisions (`ghost decide audit ...`).
//! Bulk and ad-hoc item classification lives in standalone `for-you` (`for-you decide`).
use super::commands::format_context;
use super::output::{Rendered, table};
use super::{CliError, Context, EXIT_SUCCESS};
use crate::lanes::LaneAuditEntry;
use serde_json::{Value, json};
use std::path::Path;

fn no_decision_model_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "run `ghost setup --decision local`, set `LLAMA_DECISION_BASE_URL`, or use cloud `google/gemini-decision-2`"
    } else {
        "run `omarchy models use ghost-decision-0.8b` (`ghost setup --decision local`), set `LLAMA_DECISION_BASE_URL`, or use cloud `google/gemini-decision-2`"
    }
}

/// One sentence describing the configured decision model, matching `commands::answers`.
pub(crate) fn decision_summary(model: &Value, machine: Option<&str>) -> String {
    let place = machine.unwrap_or("this machine");
    match (model["where"].as_str(), model["name"].as_str()) {
        (Some("cloud"), name) => {
            let shown = name.or_else(|| model["chosen"].as_str().filter(|chosen| !chosen.is_empty())).unwrap_or("A cloud decision model");
            format!("{shown} classifies decisions, a cloud model: data sent to the decision model leaves {place}.")
        }
        _ if *model == Value::Bool(false) => {
            format!("No decision model on {place}: {}.", no_decision_model_hint())
        }
        (_, name) => {
            let shown = name.or_else(|| model["chosen"].as_str().filter(|chosen| !chosen.is_empty())).unwrap_or("A decision model");
            format!("{shown} classifies decisions, on {place}.")
        }
    }
}

fn list_decision_models(ctx: &mut Context, search: &[String]) -> Result<i32, CliError> {
    if let Some(machine) = ctx.client()?.machine() {
        return Err(CliError::usage(format!("The decision models are on {machine}: run this there.")));
    }
    let listed = crate::decision_client::list_decision_models(ctx.runtime.env, ctx.runtime.home, search);
    let models: Vec<Value> = listed
        .iter()
        .map(|entry| {
            json!({
                "provider": entry.provider,
                "model": entry.model,
                "local": entry.local,
                "api": entry.api,
                "context": entry.context,
            })
        })
        .collect();
    ctx.emit(&json!({ "models": models }), || {
        if listed.is_empty() {
            return Rendered::Both {
                human: format!(
                    "No decision models found. Run {}, or configure `GEMINI_API_KEY` / `~/.config/ghost/gemini-api-key`.\n",
                    no_decision_model_hint().trim_start_matches("run ")
                ),
                quiet: String::new(),
            };
        }
        let rows: Vec<Vec<String>> = listed
            .iter()
            .map(|entry| {
                let kind = if entry.local { "local" } else { "cloud" };
                vec![entry.provider.clone(), entry.model.clone(), kind.to_string(), format_context(entry.context)]
            })
            .collect();
        let quiet: String = listed.iter().map(|entry| format!("{}/{}\n", entry.provider, entry.model)).collect();
        Rendered::Both { human: format!("{}\n", table(&rows, Some(&["PROVIDER", "MODEL", "WHERE", "CONTEXT"]))), quiet }
    });
    Ok(EXIT_SUCCESS)
}

fn decision_model_subcommand(ctx: &mut Context) -> Result<i32, CliError> {
    for flag in ["overrides-only", "export", "clear"] {
        if ctx.parsed.boolean(flag) || ctx.parsed.string(flag).is_some() {
            return Err(CliError::usage(format!("--{flag} is not valid with `ghost decide model`.")));
        }
    }
    let rest = &ctx.parsed.positionals[1..];
    if rest.first().map(String::as_str) == Some("list") {
        let search = rest[1..].to_vec();
        return list_decision_models(ctx, &search);
    }
    if rest.len() > 1 {
        return Err(CliError::usage("ghost decide model takes at most one model argument, or `list [search...]`."));
    }
    let chosen = rest.first().cloned();
    let body = match chosen.as_deref() {
        None => json!({ "decisionModel": ctx.request("GET", "/api/ghost", None)?.get("decisionModel").cloned().unwrap_or(Value::Bool(false)) }),
        Some("local") => ctx.request("PUT", "/api/ghost/decision-model", Some(&json!({ "model": "local" })))?,
        Some(said) if crate::config::decision_model_choice(said).is_some_and(|named| named.is_some()) => {
            ctx.request("PUT", "/api/ghost/decision-model", Some(&json!({ "model": said })))?
        }
        Some(other) => {
            return Err(CliError::usage(format!(
                "ghost decide model does not know \"{other}\"; use local, a model as `ghost decide model list` names it (<provider>/<model>), or list."
            )));
        }
    };
    let machine = ctx.client()?.machine().map(str::to_string);
    let sentence = format!("{}\n", decision_summary(&body["decisionModel"], machine.as_deref()));
    ctx.emit(&body, || match chosen {
        Some(_) => Rendered::Secondary(sentence),
        None => Rendered::Both { human: sentence, quiet: format!("{}\n", body["decisionModel"]["where"].as_str().unwrap_or("none")) },
    });
    Ok(EXIT_SUCCESS)
}

fn truncate_cell(raw: &str, max: usize) -> String {
    let clean: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max {
        clean
    } else {
        let head: String = clean.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

fn export_lanes_audit_shard(path: &Path, entries: &[LaneAuditEntry], overrides_only: bool) -> Result<(usize, usize), String> {
    let mut lines = Vec::new();
    let mut overrides = 0usize;
    for entry in entries {
        if !entry.need_lane && !entry.need_route {
            continue;
        }
        if overrides_only && entry.outcome.is_none() {
            continue;
        }
        if entry.outcome.is_some() {
            overrides += 1;
        }
        lines.push(entry.to_export_json().to_string());
    }
    let body = if lines.is_empty() { String::new() } else { format!("{}\n", lines.join("\n")) };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::private_file::ensure_private_dir(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    crate::private_file::write_text_atomic(path, &body).map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    Ok((lines.len(), overrides))
}

fn decision_audit_subcommand(ctx: &mut Context) -> Result<i32, CliError> {
    if ctx.parsed.positionals.len() > 1 {
        return Err(CliError::usage("ghost decide audit takes no extra arguments."));
    }
    if ctx.parsed.boolean("clear") {
        if ctx.parsed.boolean("overrides-only") || ctx.parsed.string("export").is_some() {
            return Err(CliError::usage("--clear cannot be combined with --overrides-only or --export."));
        }
        let body = ctx.request("DELETE", "/api/decide/audit", None)?;
        let cleared = body["cleared"].as_u64().unwrap_or(0);
        ctx.emit(&body, || Rendered::Both { human: format!("Cleared {cleared} lane-routing audit entries.\n"), quiet: format!("{cleared}\n") });
        return Ok(EXIT_SUCCESS);
    }

    let overrides_only = ctx.parsed.boolean("overrides-only");
    let export_path = ctx.parsed.string("export").map(str::to_string);

    let body = ctx.request("GET", "/api/decide/audit", None)?;
    let entries: Vec<LaneAuditEntry> =
        body["entries"].as_array().map(|arr| arr.iter().filter_map(LaneAuditEntry::from_json).collect()).unwrap_or_default();

    let mut override_lane = 0usize;
    let mut override_route = 0usize;
    let mut auto_new = 0usize;
    let mut auto_local = 0usize;
    let mut auto_cloud = 0usize;
    let mut borderline = 0usize;
    for entry in &entries {
        if entry.need_lane && entry.chosen_lane == "new" {
            auto_new += 1;
        }
        if entry.need_route {
            match entry.chosen_route.as_str() {
                "local" => auto_local += 1,
                "cloud" => auto_cloud += 1,
                _ => {}
            }
        }
        if entry.is_borderline() {
            borderline += 1;
        }
        match entry.outcome.as_deref() {
            Some("override_lane") => override_lane += 1,
            Some("override_route") => override_route += 1,
            _ => {}
        }
    }
    let overrides = override_lane + override_route;
    let shown: Vec<&LaneAuditEntry> = entries.iter().filter(|e| !overrides_only || e.outcome.is_some()).collect();

    let mut payload = json!({
        "total": entries.len(),
        "overrides": overrides,
        "overrideLane": override_lane,
        "overrideRoute": override_route,
        "autoNew": auto_new,
        "autoLocal": auto_local,
        "autoCloud": auto_cloud,
        "borderline": borderline,
        "entries": shown.iter().map(|e| e.to_json()).collect::<Vec<_>>(),
    });

    let mut export_note = String::new();
    let mut exported_count: Option<usize> = None;
    if let Some(ref dest) = export_path {
        let (rows, ov) = export_lanes_audit_shard(Path::new(dest), &entries, overrides_only).map_err(CliError::failure)?;
        exported_count = Some(rows);
        payload["export"] = json!({
            "path": dest,
            "rows": rows,
            "overrides": ov,
        });
        export_note = format!("Exported {rows} lanes audit rows ({ov} overrides) to {dest} (mode 0600).\n");
    }

    ctx.emit(&payload, || {
        let quiet = format!("{}\n", exported_count.unwrap_or(shown.len()));
        if entries.is_empty() {
            return Rendered::Both { human: format!("No lane-routing audit entries recorded yet.\n{export_note}"), quiet };
        }
        let mut out = format!(
            "Lane routing audit: {} routed ({} new lanes, {} local, {} cloud, {} borderline, {} overrides: {} lane, {} route)\n",
            entries.len(),
            auto_new,
            auto_local,
            auto_cloud,
            borderline,
            overrides,
            override_lane,
            override_route,
        );
        if !shown.is_empty() {
            let rows: Vec<Vec<String>> = shown
                .iter()
                .take(20)
                .map(|e| {
                    vec![
                        e.lane_id.clone(),
                        e.chosen_lane.clone(),
                        e.chosen_route.clone(),
                        e.outcome.clone().unwrap_or_else(|| "—".to_string()),
                        truncate_cell(&e.prompt, 48),
                    ]
                })
                .collect();
            out.push_str(&table(&rows, Some(&["LANE", "PICKED", "ROUTE", "OUTCOME", "PROMPT"])));
            out.push('\n');
            if shown.len() > 20 {
                out.push_str(&format!("(showing 20 of {} entries; use `--json` for all)\n", shown.len()));
            }
        } else if overrides_only {
            out.push_str("No implicit lane or route overrides recorded yet.\n");
        }
        if !export_note.is_empty() {
            out.push_str(&export_note);
        }
        Rendered::Both { human: out, quiet }
    });
    Ok(EXIT_SUCCESS)
}

pub fn decide_command(ctx: &mut Context) -> Result<i32, CliError> {
    match ctx.parsed.positionals.first().map(String::as_str) {
        Some("model") => decision_model_subcommand(ctx),
        Some("audit") => decision_audit_subcommand(ctx),
        Some(other) => Err(CliError::usage(format!(
            "Unknown `ghost decide` action \"{other}\". Try: ghost decide model or ghost decide audit (for bulk/item classification use `for-you decide`)"
        ))),
        None => Err(CliError::usage(
            "Missing `ghost decide` action. Try: ghost decide model or ghost decide audit (for bulk/item classification use `for-you decide`)",
        )),
    }
}
