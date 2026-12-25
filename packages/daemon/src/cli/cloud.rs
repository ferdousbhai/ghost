//! `ghost cloud`: stateless frontier offload for coding (`--cwd <repo>`),
//! complex reasoning, sanitized queries, and polished artifact writing (`--out <file>`).
use super::common::{read_argument_file_or_stdin, stdin_text};
use super::output::{Rendered, primary};
use super::{CliError, Context, EXIT_SUCCESS};
use crate::cloud::{CloudRequest, run_cloud_offload};
use crate::quota::RuntimeKind;
use serde_json::{Map, Value, json};
use std::path::PathBuf;

const MAX_CLOUD_STDIN_BYTES: u64 = 1_048_576;

pub(crate) fn cloud_command(ctx: &mut Context) -> Result<i32, CliError> {
    let runtime = match ctx.parsed.string("runtime").map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => match RuntimeKind::parse(&raw.to_ascii_lowercase()) {
            Some(rt) if rt.is_cloud() => Some(rt),
            _ => return Err(CliError::usage(format!("Unknown --runtime \"{raw}\". Try: --runtime agy, claude, or codex"))),
        },
    };

    let cwd = ctx.parsed.string("cwd").map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from);
    let out = ctx.parsed.string("out").map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from);
    let file_path = ctx.parsed.string("file").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let overwrite = ctx.parsed.boolean("overwrite");
    let dry_run = ctx.parsed.boolean("dry-run");
    let allow_sensitive = ctx.parsed.boolean("allow-sensitive");

    let pos_text = match ctx.parsed.positionals.as_slice() {
        [] => String::new(),
        [only] if only == "-" => stdin_text(&mut ctx.runtime.stdin, Some(MAX_CLOUD_STDIN_BYTES)).map_err(CliError::usage)?,
        words => words.join(" "),
    };
    let file_text = match file_path.as_deref() {
        Some(path) => Some(read_argument_file_or_stdin(path, &mut ctx.runtime.stdin)?),
        None => None,
    };
    let mut prompt = match (pos_text.trim().is_empty(), file_text) {
        (false, Some(body)) if !body.trim().is_empty() => format!("{}\n\n{}", pos_text.trim(), body.trim_end()),
        (false, _) => pos_text,
        (true, Some(body)) => body,
        (true, None) if !ctx.runtime.stdin.is_tty => stdin_text(&mut ctx.runtime.stdin, Some(MAX_CLOUD_STDIN_BYTES)).map_err(CliError::usage)?,
        (true, None) => String::new(),
    };
    prompt = prompt.trim().to_string();
    if prompt.is_empty() {
        return Err(CliError::usage("Prompt cannot be empty. Try: ghost cloud \"<sanitized prompt>\" (or --file <path>)"));
    }

    let input_file = file_path.as_deref().filter(|p| *p != "-").map(PathBuf::from);
    let process_cwd = std::env::current_dir().unwrap_or_else(|_| ctx.runtime.home.to_path_buf());
    let req = CloudRequest { prompt, cwd, input_file, out, runtime, overwrite, dry_run, allow_sensitive };
    let res = run_cloud_offload(&req, ctx.runtime.env, ctx.runtime.home, &process_cwd)
        .map_err(|(is_usage, msg)| if is_usage { CliError::usage(msg) } else { CliError::failure(msg) })?;

    let mut payload = Map::new();
    payload.insert("ok".to_string(), json!(true));
    payload.insert("runtime".to_string(), json!(res.runtime.as_str()));
    payload.insert("candidates".to_string(), json!(res.candidates.iter().map(|r| r.as_str()).collect::<Vec<_>>()));
    payload.insert("isolated".to_string(), json!(res.isolated));
    payload.insert("cwd".to_string(), json!(res.cwd_label));
    payload.insert("bytes".to_string(), json!(res.bytes));
    payload.insert("lines".to_string(), json!(res.lines));
    if res.dry_run {
        payload.insert("dryRun".to_string(), json!(true));
        if let Some(out_path) = &res.out_path {
            payload.insert("out".to_string(), json!(out_path.display().to_string()));
        }
        let body = Value::Object(payload);
        let cand_csv = res.candidates.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", ");
        let out_note = res.out_path.as_ref().map_or_else(String::new, |p| format!(", out={}", p.display()));
        let human = format!(
            "Dry run (nothing sent to cloud): runtime={} (candidates: {cand_csv}), cwd={}, prompt={}B{out_note}\n",
            res.runtime.as_str(),
            res.cwd_label,
            res.bytes
        );
        ctx.emit(&body, || Rendered::Both { human, quiet: format!("{}\n", res.runtime.as_str()) });
        return Ok(EXIT_SUCCESS);
    }

    if let Some(out_path) = &res.out_path {
        let preview = crate::text::clean_line(&res.text, 240);
        payload.insert("out".to_string(), json!(out_path.display().to_string()));
        payload.insert("preview".to_string(), json!(preview));
        let body = Value::Object(payload);
        let human = format!(
            "Wrote {} bytes ({} {}) to {} via {}.\n",
            res.bytes,
            res.lines,
            if res.lines == 1 { "line" } else { "lines" },
            out_path.display(),
            res.runtime.as_str()
        );
        let quiet = format!("{}\n", out_path.display());
        ctx.emit(&body, || Rendered::Both { human, quiet });
        return Ok(EXIT_SUCCESS);
    }

    payload.insert("text".to_string(), json!(res.text));
    let body = Value::Object(payload);
    let rendered = if res.text.trim().is_empty() { "(no output)\n".to_string() } else { res.text };
    ctx.emit(&body, || primary(rendered));
    Ok(EXIT_SUCCESS)
}
