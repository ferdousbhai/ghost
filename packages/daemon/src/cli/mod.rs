//! The `ghost` command line, a client of the daemon's HTTP API.
//! The verbs, flags, sentences and exit codes here are text a ghost's prompt
//! and the owner's scripts rely
//! on. Nothing in this tree reads the process's environment, home or streams:
//! they come in through [`CliRuntime`].
mod account;
mod args;
mod cloud;
mod commands;
mod common;
mod decide;
mod output;
mod say;
mod setup;
#[cfg(test)]
mod tests;

use crate::client::{CONTROL_TIMEOUT, Client, ClientError};
use crate::env::Env;
use crate::help_topics::{HELP_TOPICS, render_help_topic};
use args::{COMMON, ParsedArgs, parse_args};
use output::{CommandDocumentation, Rendered, render_command_help, render_exit_codes, render_usage};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

const EXIT_SUCCESS: i32 = 0;
const EXIT_FAILURE: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_UNREACHABLE: i32 = 3;
const EXIT_UNAUTHORIZED: i32 = 4;
const EXIT_NOT_FOUND: i32 = 5;
const EXIT_CONFLICT: i32 = 6;
const EXIT_INTERRUPTED: i32 = 130;

/// Every exit code and what it means, as `ghost help exit-codes` prints them.
const EXIT_CODES: &[(i32, &str)] = &[
    (EXIT_SUCCESS, "success"),
    (EXIT_FAILURE, "turn or action failed"),
    (EXIT_USAGE, "usage error"),
    (EXIT_UNREACHABLE, "daemon unreachable"),
    (EXIT_UNAUTHORIZED, "unauthorized"),
    (EXIT_NOT_FOUND, "not found"),
    (EXIT_CONFLICT, "busy or conflict"),
    (EXIT_INTERRUPTED, "interrupted at the terminal (Ctrl-C)"),
];

/// A command's piped input: a stream to read to its end, and whether it is a
/// terminal, since a command never waits on one for text nobody was asked to type.
pub struct Stdin<'a> {
    pub reader: Box<dyn Read + 'a>,
    pub is_tty: bool,
}

/// Everything a command may touch of the process it runs in.
pub struct CliRuntime<'a> {
    pub env: &'a Env,
    pub home: &'a Path,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    pub stdin: Stdin<'a>,
    /// Tool activity is dimmed only when stdout is a terminal.
    pub stdout_is_tty: bool,
}

/// A failure with the exit code it ends the command with.
#[derive(Debug)]
pub(crate) struct CliError {
    pub exit_code: i32,
    pub message: String,
}

impl CliError {
    /// A command line that cannot be run as written (exit 2).
    pub fn usage(message: impl Into<String>) -> Self {
        Self { exit_code: EXIT_USAGE, message: message.into() }
    }
    /// Anything else that went wrong (exit 1).
    pub fn failure(message: impl Into<String>) -> Self {
        Self { exit_code: EXIT_FAILURE, message: message.into() }
    }
}

/// The client's failure as this command line's sentence and exit code.
impl From<ClientError> for CliError {
    fn from(error: ClientError) -> Self {
        let exit_code = match &error {
            ClientError::Unreachable(_) | ClientError::UnreachableAt { .. } => EXIT_UNREACHABLE,
            ClientError::Unauthorized { .. } | ClientError::Refused { .. } | ClientError::Status { status: 403, .. } => EXIT_UNAUTHORIZED,
            ClientError::Status { status: 404, .. } => EXIT_NOT_FOUND,
            ClientError::Status { status: 409, .. } => EXIT_CONFLICT,
            ClientError::Configuration(_) => EXIT_USAGE,
            ClientError::Status { .. } | ClientError::Protocol(_) => EXIT_FAILURE,
        };
        let message = match &error {
            ClientError::Unreachable(why) => {
                let hint = if cfg!(target_os = "macos") {
                    "Try: launchctl list | grep ghostd (or `ghost setup --status`)"
                } else {
                    "Try: systemctl --user status ghostd.service (or `ghost setup --status`)"
                };
                format!("cannot reach ghostd: {why}. {hint}")
            }
            ClientError::UnreachableAt { address, why } => {
                format!("cannot reach the ghost at {address}: {why}. Try: ghost use local (or check Tailscale on that machine)")
            }
            _ => error.to_string(),
        };
        Self { exit_code, message }
    }
}

/// Why `ghost use` saved nothing, as this command line's exit code.
impl From<crate::ghosts::Refusal> for CliError {
    fn from(refusal: crate::ghosts::Refusal) -> Self {
        use crate::ghosts::Refusal;
        let exit_code = match &refusal {
            Refusal::Usage(_) => EXIT_USAGE,
            Refusal::Unreachable(_) => EXIT_UNREACHABLE,
            Refusal::Refused(_) => EXIT_UNAUTHORIZED,
            Refusal::Failed(_) => EXIT_FAILURE,
        };
        Self { exit_code, message: refusal.message().to_string() }
    }
}

/// One command's run: its arguments, the runtime, and the daemon client,
/// which is made on first use so a verb that needs no daemon never looks for one.
pub(crate) struct Context<'r, 'a> {
    pub parsed: ParsedArgs,
    pub runtime: &'r mut CliRuntime<'a>,
    /// How long a control request may take.
    pub timeout: Duration,
    client: Option<Client>,
}

impl Context<'_, '_> {
    pub fn client(&mut self) -> Result<&mut Client, CliError> {
        if self.client.is_none() {
            self.client = Some(Client::discover(self.runtime.env, self.runtime.home)?);
        }
        Ok(self.client.as_mut().expect("just set"))
    }

    /// ` on <machine>` when the ghost is on another machine, for a sentence that names a place there; else nothing.
    pub fn elsewhere(&mut self) -> Result<String, CliError> {
        Ok(self.client()?.machine().map_or_else(String::new, |machine| format!(" on {machine}")))
    }

    /// A control request to the daemon.
    pub fn request(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, CliError> {
        let timeout = self.timeout;
        Ok(self.client()?.request(method, path, body, Some(timeout))?)
    }

    pub fn out(&mut self, text: &str) {
        output::write(self.runtime.stdout, text);
    }

    pub fn err(&mut self, text: &str) {
        output::write(self.runtime.stderr, text);
    }

    /// Print a result: the API body under `--json`, else what `render` makes
    /// of it, of which `-q` keeps only the primary part.
    pub fn emit(&mut self, body: &Value, render: impl FnOnce() -> Rendered) {
        if self.parsed.boolean("json") {
            output::write_json(self.runtime.stdout, body);
            return;
        }
        let quiet = self.parsed.boolean("quiet");
        let text = match render() {
            Rendered::Secondary(_) if quiet => String::new(),
            Rendered::Secondary(text) => text,
            Rendered::Both { human, quiet: kept } => {
                if quiet {
                    kept
                } else {
                    human
                }
            }
        };
        if !text.is_empty() {
            self.out(&text);
        }
    }
}

type Run = fn(&mut Context) -> Result<i32, CliError>;

struct Command {
    doc: CommandDocumentation,
    /// The fewest and the most positionals after the verb.
    positionals: (usize, usize),
    /// Flags this verb alone accepts, on top of the common ones.
    boolean: &'static [&'static str],
    value: &'static [&'static str],
    run: Run,
}

/// The command catalog, in the order the usage screen lists it.
fn commands() -> Vec<Command> {
    let command = |verb, usage: &str, summary, example, positionals, boolean, value, run| Command {
        doc: CommandDocumentation { verb, usage: usage.to_string(), summary, example },
        positionals,
        boolean,
        value,
        run,
    };
    let none: &[&str] = &[];
    vec![
        command(
            "say",
            "say [text] [--lane <id>] [--follow-up] [--steer] [--no-wait] [--aside] [--json] [-q]",
            "Send a turn, target a thread with --lane, queue a follow-up, steer one into the running turn, or ask a parallel aside.",
            "ghost say \"What is on today?\"",
            (0, usize::MAX),
            &["follow-up", "steer", "no-wait", "aside"],
            &["lane"],
            say::say_command as Run,
        ),
        command(
            "stop",
            "stop [--lane <id>] [--all] [--json] [-q]",
            "Stop the running turn, one specific lane, or all running turns with --all.",
            "ghost stop",
            (0, 0),
            &["all"],
            &["lane"],
            commands::stop_command,
        ),
        command(
            "lane",
            "lane [list [--all | --closed] | close <id> [--stop] [--reopen]] [--json] [-q]",
            "List working, open, or closed threads, or close/reopen one.",
            "ghost lane list",
            (0, 2),
            &["all", "closed", "reopen", "stop"],
            none,
            commands::lane_command,
        ),
        command(
            "show",
            "show [--index] [--search <query>] [--all] [--session <id>] [--lane <id>] [--role <role>] [--since <date>] [--until <date>] [--around <n>] [--limit <n>] [--offset <n>] [--json] [-q]",
            "Print, index, or search conversation history across the live log and archived sessions.",
            "ghost show --search \"invoice\" --all",
            (0, 0),
            &["index", "all"],
            &["search", "session", "lane", "role", "since", "until", "around", "limit", "offset"],
            commands::show_command,
        ),
        command(
            "archive",
            "archive [list | delete <id|--all> --yes] [--json] [-q]",
            "List archived conversation sessions or permanently wipe them for privacy.",
            "ghost archive list",
            (0, 2),
            &["yes", "all"],
            none,
            commands::archive_command,
        ),
        command(
            "new",
            "new --yes [--json] [-q]",
            "Start over: move the conversation to recoverable Trash.",
            "ghost new --yes",
            (0, 0),
            &["yes"],
            none,
            commands::new_command,
        ),
        command(
            "answer",
            "answer [text...] [--id <id>] [--pick <val>] [--set <qid=val>] [--other <qid=text>] [--cancel] [--json] [-q]",
            "Answer or cancel the ghost's open mid-turn question.",
            "ghost answer \"North pier\"",
            (0, usize::MAX),
            &["cancel"],
            &["id", "pick", "set", "other"],
            commands::answer_command,
        ),
        command(
            "instructions",
            "instructions [show | set <file> | learn [--since <iso>] [--advance] [--reject <rule>] [--max <n>] [--min-signals <n>]] [--json] [-q]",
            "Print or replace the persona file, or mine recent feedback signals to update it.",
            "ghost instructions learn --json",
            (0, 2),
            &["advance"],
            &["since", "reject", "max", "min-signals"],
            commands::instructions_command,
        ),
        command(
            "learn",
            "learn [undo | instructions] [--now] [--undo] [--force] [--key <key>] [--overnight <on|off>] [--json] [-q]",
            "Inspect, run, or undo For you & routing memory updates, link an account key, or toggle overnight updates.",
            "ghost learn",
            (0, 1),
            &["now", "undo", "force"],
            &["key", "overnight"],
            commands::learn_command,
        ),
        command(
            "status",
            "status [--conversation] [--json] [-q]",
            "Check the daemon, and say what the conversation is doing.",
            "ghost status --json",
            (0, 0),
            &["conversation"],
            none,
            commands::status_command,
        ),
        command(
            "use",
            "use [machine|local] [--json] [-q]",
            "Say which machine's ghost answers here; with no machine, list the ghosts on your tailnet to pick from.",
            "ghost use alarm",
            (0, 1),
            none,
            none,
            commands::use_command,
        ),
        command(
            "model",
            "model [default|local|agy|claude|codex|<rt>@<acct>|api:<id>|<model>|list|order [default|<target>...]] [--json] [-q]",
            "Say or choose which provider, account, API key, or model answers, list models, or set fallback order.",
            "ghost model claude@summonghost",
            (0, usize::MAX),
            none,
            none,
            commands::model_command,
        ),
        command(
            "account",
            "account [list | add <provider> [label] [--api] [--id <slug>] [--base-url <url>] [--protocol openai|anthropic] [--model <id>] [--key-stdin | --key-file <path> | --key-env <VAR>] [--no-verify] | remove <target> --yes] [--json] [-q]",
            "List, add, or remove subscription accounts and API-key providers.",
            "ghost account add anthropic Work --api --key-stdin",
            (0, 3),
            &["api", "key-stdin", "no-verify", "yes"],
            &["id", "base-url", "protocol", "model", "key-file", "key-env"],
            account::account_command,
        ),
        command(
            "setup",
            "setup [--status | --plan | --yes] [--mode <both|cloud|local>] [--cloud <csv|none>] [--local] [--local-model <id|auto>] [--decision <local|google|none>] [--remove-local] [--json] [-q]",
            "Set up cloud subscriptions, hardware-matched local models, and the decision model.",
            "ghost setup",
            (0, 0),
            &["status", "plan", "yes", "local", "remove-local"],
            &["mode", "cloud", "local-model", "decision"],
            setup::setup_command,
        ),
        command(
            "decide",
            "decide <model [local|<provider>/<model>|list] | audit [--overrides-only] [--export <file>] [--clear]> [--json] [-q]",
            "Inspect or choose the decision model, or audit/export lane-routing decisions.",
            "ghost decide model",
            (1, usize::MAX),
            &["overrides-only", "clear"],
            &["export"],
            decide::decide_command,
        ),
        command(
            "world",
            "world [map [set <file>] | run <name> [args...] | verify | prune <name>] [--json] [-q]",
            "Inspect, run, verify, or prune Ghost's local symbolic world model (map.json and compiled skills).",
            "ghost world verify",
            (0, usize::MAX),
            none,
            none,
            commands::world_command,
        ),
        command(
            "cloud",
            "cloud [prompt...] [--cwd <dir>] [--out <file>] [--file <path>] [--runtime <agy|claude|codex>] [--overwrite] [--dry-run] [--allow-sensitive] [--json] [-q]",
            "Offload coding (--cwd), complex reasoning, or polished artifact writing (--out) to an available cloud CLI.",
            "ghost cloud \"Write an architecture RFC for an HTTP pool\" --out spec.md",
            (0, usize::MAX),
            &["overwrite", "dry-run", "allow-sensitive"],
            &["cwd", "out", "file", "runtime"],
            cloud::cloud_command,
        ),
        command(
            "help",
            &format!("help [command|exit-codes|{}]", HELP_TOPICS.join("|")),
            "Show command help, the exit-code table, or one recipe the ghost's prompt points at.",
            "ghost help memory",
            (0, 1),
            none,
            none,
            help_command,
        ),
    ]
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn closest_match<'a>(needle: &str, candidates: impl IntoIterator<Item = &'a str>, max_dist: usize) -> Option<&'a str> {
    let low = needle.to_ascii_lowercase();
    let mut best: Option<(usize, &'a str)> = None;
    for cand in candidates {
        let c_low = cand.to_ascii_lowercase();
        let dist = if c_low.starts_with(&low) && low.len() >= 3 { 1 } else { edit_distance(&low, &c_low) };
        if dist <= max_dist && best.is_none_or(|(bd, _)| dist < bd) {
            best = Some((dist, cand));
        }
    }
    best.map(|(_, c)| c)
}

fn suggest_command(verb: &str, commands: &[Command]) -> String {
    match verb.to_ascii_lowercase().as_str() {
        "ask" | "chat" | "send" | "prompt" | "tell" => "ghost say \"<message>\"".to_string(),
        "cancel" | "abort" | "kill" => "ghost stop".to_string(),
        "list" => "ghost lane list (or `ghost show --index`)".to_string(),
        "threads" | "lanes" => "ghost lane list".to_string(),
        "search" | "find" | "grep" => "ghost show --search \"<query>\"".to_string(),
        "history" | "log" | "logs" | "transcript" | "read" => "ghost show --limit 20".to_string(),
        "reset" | "clear" => "ghost new --yes".to_string(),
        "reply" => "ghost answer \"<choice>\"".to_string(),
        "persona" | "rules" => "ghost instructions show".to_string(),
        "train" | "memory" | "consolidate" => "ghost learn".to_string(),
        "doctor" | "health" | "info" | "ping" | "check" => "ghost status".to_string(),
        "models" => "ghost model list".to_string(),
        "accounts" | "key" | "keys" | "apikey" | "provider" | "providers" => "ghost account list".to_string(),
        "skills" | "map" => "ghost world".to_string(),
        "archives" | "sessions" => "ghost archive list".to_string(),
        _ => match closest_match(verb, commands.iter().map(|c| c.doc.verb), 2) {
            Some(best) => format!("ghost {best} --help"),
            None => "ghost help".to_string(),
        },
    }
}

fn suggest_help_topic(topic: &str, commands: &[Command]) -> Option<String> {
    let candidates = HELP_TOPICS.iter().copied().chain(std::iter::once("exit-codes")).chain(commands.iter().map(|c| c.doc.verb));
    closest_match(topic, candidates, 2).map(str::to_string)
}

fn suggest_command_flag<'a>(unknown: &str, command: &Command) -> Option<&'a str> {
    let candidates = COMMON.iter().copied().chain(command.boolean.iter().copied()).chain(command.value.iter().copied());
    closest_match(unknown, candidates, 2)
}

fn unknown_option_error(raw_flag: &str, command: Option<&Command>) -> CliError {
    match command {
        Some(cmd) => {
            let bare = raw_flag.trim_start_matches('-');
            let suggestion = (!bare.is_empty() && raw_flag.starts_with("--"))
                .then(|| suggest_command_flag(bare, cmd))
                .flatten()
                .map(|m| format!(" Did you mean `--{m}`?"))
                .unwrap_or_default();
            CliError::usage(format!("Unknown option '{raw_flag}' for `ghost {}`.{suggestion} Try: ghost help {}", cmd.doc.verb, cmd.doc.verb))
        }
        None => CliError::usage(format!("Unknown option '{raw_flag}'. Try: ghost help")),
    }
}

fn usage_text(commands: &[Command]) -> String {
    render_usage(&commands.iter().map(|command| &command.doc).collect::<Vec<_>>())
}

/// `ghost help [command|exit-codes|<topic>]`; none of it needs the daemon.
fn help_command(ctx: &mut Context) -> Result<i32, CliError> {
    let commands = commands();
    let text = match ctx.parsed.positionals.first().map(String::as_str) {
        None => usage_text(&commands),
        Some(topic) => match render_help_topic(topic) {
            Some(recipe) => recipe,
            None if topic == "exit-codes" => render_exit_codes(EXIT_CODES),
            None => {
                let command =
                    commands.iter().find(|candidate| candidate.doc.verb == topic).ok_or_else(|| match suggest_help_topic(topic, &commands) {
                        Some(best) => CliError::usage(format!("Unknown help topic: {topic}. Try: ghost help {best}")),
                        None => {
                            CliError::usage(format!("Unknown help topic: {topic}. Try: ghost help (topics: {}, exit-codes)", HELP_TOPICS.join(", ")))
                        }
                    })?;
                render_command_help(&command.doc)
            }
        },
    };
    ctx.out(&text);
    Ok(EXIT_SUCCESS)
}

fn dispatch(argv: &[String], runtime: &mut CliRuntime, timeout: Duration) -> Result<i32, CliError> {
    let commands = commands();
    // Forward arbitrary skill flags directly for `ghost world run <name> [args...]` without needing `--`.
    if argv.first().map(String::as_str) == Some("world")
        && argv.get(1).map(String::as_str) == Some("run")
        && let Some(name) = argv.get(2).map(String::as_str)
        && !matches!(name, "-h" | "--help")
    {
        let mut rest = &argv[3..];
        if rest.first().map(String::as_str) == Some("--") {
            rest = &rest[1..];
        }
        return commands::world_run_passthrough(name, rest, runtime);
    }
    // Every verb's flags are known while the verb is found; the verb is then
    // held to its own, so another verb's flag is the unknown option it is.
    let every =
        |flags: fn(&Command) -> &'static [&'static str]| commands.iter().flat_map(|command| flags(command).iter().copied()).collect::<Vec<_>>();
    let mut parsed = match parse_args(argv, &every(|command| command.boolean), &every(|command| command.value)) {
        Ok(parsed) => parsed,
        Err(err) => {
            if let Some(raw_flag) = err.message.strip_prefix("Unknown option '").and_then(|s| s.strip_suffix("'.")) {
                let inferred = argv
                    .iter()
                    .take_while(|w| *w != "--")
                    .find(|w| !w.starts_with('-'))
                    .and_then(|verb| commands.iter().find(|c| c.doc.verb == verb.as_str()));
                return Err(unknown_option_error(raw_flag, inferred));
            }
            return Err(err);
        }
    };
    if parsed.boolean("version") {
        output::write(runtime.stdout, &format!("{}\n", crate::VERSION));
        return Ok(EXIT_SUCCESS);
    }
    if parsed.positionals.is_empty() {
        output::write(runtime.stdout, &usage_text(&commands));
        return Ok(EXIT_SUCCESS);
    }
    let verb = parsed.positionals.remove(0);
    let command = commands
        .iter()
        .find(|candidate| candidate.doc.verb == verb)
        .ok_or_else(|| CliError::usage(format!("Unknown command: {verb}. Try: {}", suggest_command(&verb, &commands))))?;
    let takes = |flag: &str| COMMON.contains(&flag) || command.boolean.contains(&flag) || command.value.contains(&flag);
    if let Some((flag, _)) = parsed.flags.iter().find(|(flag, _)| !takes(flag)) {
        return Err(unknown_option_error(&format!("--{flag}"), Some(command)));
    }
    if parsed.boolean("help") {
        output::write(runtime.stdout, &render_command_help(&command.doc));
        return Ok(EXIT_SUCCESS);
    }
    let (minimum, maximum) = command.positionals;
    if parsed.positionals.len() < minimum || parsed.positionals.len() > maximum {
        return Err(CliError::usage(format!("Usage: ghost {}", command.doc.usage)));
    }
    (command.run)(&mut Context { parsed, runtime, timeout, client: None })
}

/// `ghost_cli` with the bound on a control request given.
fn run(args: &[String], mut runtime: CliRuntime, timeout: Duration) -> i32 {
    match dispatch(args, &mut runtime, timeout) {
        Ok(code) => code,
        Err(error) => {
            output::write(runtime.stderr, &format!("ghost: {}\n", error.message));
            error.exit_code
        }
    }
}

/// Validate a parsed `ghost <argv...>` command line against the real CLI parser,
/// flag catalog, positional bounds, help topics, and sub-actions without running it.
#[cfg(test)]
pub(crate) fn validate_cli_invocation(argv: &[String]) -> Result<(), String> {
    let commands = commands();
    if argv.is_empty() {
        return Ok(());
    }
    if argv.first().map(String::as_str) == Some("world")
        && argv.get(1).map(String::as_str) == Some("run")
        && argv.get(2).is_some_and(|name| !name.is_empty())
    {
        return Ok(());
    }
    let every =
        |flags: fn(&Command) -> &'static [&'static str]| commands.iter().flat_map(|command| flags(command).iter().copied()).collect::<Vec<_>>();
    let all_bool = every(|command| command.boolean);
    let all_value = every(|command| command.value);
    let mut parsed = match parse_args(argv, &all_bool, &all_value) {
        Ok(parsed) => parsed,
        // Prose snippets sometimes cite a value flag by name without its argument (e.g. `ghost show --search`).
        // Retry once with a placeholder value ONLY when the trailing flag itself lacks a value so real unknown flags still fail.
        Err(err) if err.message.ends_with(" needs a value.") && argv.last().is_some_and(|last| last.starts_with("--") && !last.contains('=')) => {
            let mut with_placeholder = argv.to_vec();
            with_placeholder.push("<value>".to_string());
            parse_args(&with_placeholder, &all_bool, &all_value).map_err(|e| e.message)?
        }
        Err(err) => return Err(err.message),
    };
    if parsed.boolean("version") || parsed.positionals.is_empty() {
        return Ok(());
    }
    let verb = parsed.positionals.remove(0);
    let command = commands.iter().find(|candidate| candidate.doc.verb == verb).ok_or_else(|| format!("Unknown command: {verb}"))?;
    let takes = |flag: &str| COMMON.contains(&flag) || command.boolean.contains(&flag) || command.value.contains(&flag);
    if let Some((flag, _)) = parsed.flags.iter().find(|(flag, _)| !takes(flag)) {
        return Err(format!("Unknown option '--{flag}'."));
    }
    let (minimum, maximum) = command.positionals;
    if parsed.positionals.len() < minimum || parsed.positionals.len() > maximum {
        return Err(format!("Usage: ghost {}", command.doc.usage));
    }
    if verb == "help"
        && let Some(target) = parsed.positionals.first().map(String::as_str)
        && target != "exit-codes"
        && !target.starts_with('<')
        && render_help_topic(target).is_none()
        && !commands.iter().any(|candidate| candidate.doc.verb == target)
    {
        return Err(format!("Unknown help topic: {target}"));
    }
    match (verb.as_str(), parsed.positionals.first().map(String::as_str)) {
        ("archive", Some(sub)) if !matches!(sub, "list" | "delete") => {
            return Err(format!("Unknown archive action: {sub}"));
        }
        ("lane", Some(sub)) if !matches!(sub, "list" | "close") => {
            return Err(format!("Unknown lane action: {sub}"));
        }
        ("instructions", Some(sub)) if !matches!(sub, "show" | "set" | "learn") => {
            return Err(format!("Unknown instructions action: {sub}"));
        }
        ("learn", Some(sub)) if !matches!(sub, "undo" | "instructions") => {
            return Err(format!("Unknown learn action: {sub}"));
        }
        ("account", Some(sub)) if !matches!(sub, "list" | "add" | "remove") => {
            return Err(format!("Unknown account action: {sub}"));
        }
        ("world", Some(sub)) if !matches!(sub, "map" | "run" | "verify" | "prune") => {
            return Err(format!("Unknown world action: {sub}"));
        }
        ("decide", Some(sub)) if !matches!(sub, "model" | "audit") => {
            return Err(format!("Unknown decide action: {sub}"));
        }
        _ => {}
    }
    Ok(())
}

/// The whole `ghost` command: run `args` (without the program name) and
/// return the exit code. A failure is one `ghost: <why>` line on stderr.
pub fn ghost_cli(args: &[String], runtime: CliRuntime) -> i32 {
    run(args, runtime, CONTROL_TIMEOUT)
}
