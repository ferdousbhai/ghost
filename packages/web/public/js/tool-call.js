/**
 * Human-readable single-line labels and structured checklist extraction across
 * all supported runtimes (`local`, `agy`, `claude`, `codex`), mirroring
 * `ghostd::turn::call_shown` and `steps_of`.
 */

const STEP_GLYPHS = {
  done: "✓",
  in_progress: "▸",
  pending: "○",
  failed: "✗",
  skipped: "–",
};

function firstLine(args, keys) {
  if (!args || typeof args !== "object") return "";
  for (const key of keys) {
    if (typeof args[key] !== "string") continue;
    for (const raw of args[key].trim().split("\n")) {
      const line = raw.replace(/\s+/gu, " ").trim();
      if (line) return line;
    }
  }
  return "";
}

function shortPath(path) {
  const clean = String(path || "").trim().replace(/\/+$/u, "");
  const idx = clean.lastIndexOf("/");
  return idx >= 0 ? clean.slice(idx + 1) || clean : clean;
}

function clip(text, max = 200) {
  return text.length > max ? text.slice(0, max - 1) + "…" : text;
}

/** Extract normalized checklist items from an `update_steps` tool call, or null. */
export function stepsOf(toolName, args) {
  if (toolName !== "update_steps" || !Array.isArray(args?.steps)) return null;
  const out = [];
  for (const step of args.steps) {
    const title = typeof step?.title === "string" ? step.title.trim() : "";
    if (!title) continue;
    const raw = typeof step?.status === "string" ? step.status : "pending";
    const status = Object.hasOwn(STEP_GLYPHS, raw) ? raw : "pending";
    out.push({ title, status, glyph: STEP_GLYPHS[status] });
  }
  return out.length ? out : null;
}

/** Category of a tool call for accurate working-fold summaries (`worked()`). */
export function toolKind(toolName) {
  if (toolName === "bash" || toolName === "run_command") return "bash";
  if (toolName === "ask_question" || toolName === "question") return "ask";
  if (toolName === "update_steps") return "steps";
  if (toolName === "read_file") return "read";
  if (toolName === "write_file" || toolName === "edit_file") return "edit";
  if (toolName === "search_web" || toolName === "WebFetch") return "search";
  if (["invoke_subagent", "Agent", "Task", "manage_subagents", "define_subagent"].includes(toolName)) return "subagent";
  if (["manage_task", "schedule", "run_workflow", "swarm", "Monitor"].includes(toolName)) return "task";
  return "tool";
}

/** The line for a tool call: the call itself, never what came back. */
export function toolCall(toolName, args) {
  switch (toolName) {
    case "bash":
    case "run_command": {
      const said = firstLine(args, ["description", "toolSummary"]);
      if (said) return clip(said, 200);
      const command = firstLine(args, ["command", "CommandLine"]);
      return "$ " + (command.length > 1200 ? command.slice(0, 1199) + "…" : command || "…");
    }
    case "ask_question":
    case "question":
      return "Asking you";
    case "read_file": {
      const path = firstLine(args, ["Path", "path", "file_path"]);
      if (!path) return "Reading file";
      const base = shortPath(path);
      const start = Number.isInteger(args?.StartLine) ? args.StartLine : Number.isInteger(args?.start_line) ? args.start_line : null;
      const end = Number.isInteger(args?.EndLine) ? args.EndLine : Number.isInteger(args?.end_line) ? args.end_line : null;
      if (start !== null && end !== null) return `Reading ${base}:${start}-${end}`;
      if (start !== null) return `Reading ${base}:${start}+`;
      return `Reading ${base}`;
    }
    case "write_file": {
      const verb = args?.Append === true || args?.append === true ? "Appending to" : "Writing";
      const path = firstLine(args, ["Path", "path", "file_path"]);
      return path ? `${verb} ${shortPath(path)}` : `${verb} file`;
    }
    case "edit_file": {
      const path = firstLine(args, ["Path", "path", "file_path"]);
      if (!path) return "Editing file";
      const base = shortPath(path);
      const edits = Array.isArray(args?.Edits) ? args.Edits.length : 0;
      return edits > 1 ? `Editing ${base} (${edits} edits)` : `Editing ${base}`;
    }
    case "search_web": {
      const query = firstLine(args, ["query", "Query"]);
      const domain = firstLine(args, ["domain", "Domain"]);
      if (query && domain) return clip(`Searching web: ${query} (${domain})`, 200);
      if (query) return clip(`Searching web: ${query}`, 200);
      return "Searching web";
    }
    case "Grep": {
      const pattern = firstLine(args, ["pattern"]);
      return pattern ? clip(`Searching: ${pattern}`, 200) : "Searching files";
    }
    case "Glob": {
      const pattern = firstLine(args, ["pattern"]);
      return pattern ? clip(`Finding files: ${pattern}`, 200) : "Finding files";
    }
    case "WebFetch": {
      const url = firstLine(args, ["url"]);
      return url ? clip(`Fetching ${url}`, 200) : "Fetching web page";
    }
    case "Skill": {
      const skill = firstLine(args, ["skill", "name"]);
      return skill ? clip(`Using skill: ${skill}`, 200) : "Using skill";
    }
    case "LSP": {
      const op = firstLine(args, ["operation"]);
      const path = firstLine(args, ["filePath", "file_path", "path"]);
      if (op && path) return `Code lookup (${op}): ${shortPath(path)}`;
      if (op) return `Code lookup (${op})`;
      return "Code lookup";
    }
    case "ToolSearch": {
      const query = firstLine(args, ["query"]);
      return query ? clip(`Loading tool: ${query}`, 200) : "Loading tools";
    }
    case "Monitor": {
      const desc = firstLine(args, ["description", "command"]);
      return desc ? clip(`Monitoring: ${desc}`, 200) : "Monitoring process";
    }
    case "EnterPlanMode":
      return "Entering plan mode";
    case "ExitPlanMode":
      return "Reviewing plan";
    case "EnterWorktree": {
      const name = firstLine(args, ["name"]);
      return name ? `Opening worktree: ${name}` : "Opening worktree";
    }
    case "ExitWorktree":
      return "Leaving worktree";
    case "PushNotification": {
      const title = firstLine(args, ["title", "message"]);
      return title ? clip(`Sending alert: ${title}`, 200) : "Sending alert";
    }
    case "RemoteTrigger": {
      const name = firstLine(args, ["name", "id", "action"]);
      return name ? clip(`Remote trigger: ${name}`, 200) : "Running remote trigger";
    }
    case "McpTaskCheck":
      return "Checking MCP task";
    case "ReportFindings":
      return "Reporting findings";
    case "DesignSync":
      return "Syncing design";
    case "SendToProject":
    case "SendToProjectContext": {
      const target = firstLine(args, ["project", "target", "message"]);
      return target ? clip(`Sending to project: ${target}`, 200) : "Sending to project";
    }
    case "image_generation": {
      const prompt = firstLine(args, ["prompt", "revisedPrompt"]);
      return prompt ? clip(`Generating image: ${prompt}`, 200) : "Generating image";
    }
    case "sleep": {
      const ms = Number.isInteger(args?.duration_ms) ? args.duration_ms : Number.isInteger(args?.durationMs) ? args.durationMs : null;
      return ms !== null && ms >= 1000 ? `Waiting ${Math.ceil(ms / 1000)}s` : "Waiting…";
    }
    case "review_mode": {
      const review = firstLine(args, ["review"]);
      if (args?.exited === true) return review ? clip(`Finished review: ${review}`, 200) : "Finished review";
      return review ? clip(`Reviewing: ${review}`, 200) : "Reviewing changes";
    }
    case "Agent":
    case "Task": {
      const desc = firstLine(args, ["description", "subagent_type"]);
      return desc ? clip(`Subagent: ${desc}`, 200) : "Running subagent";
    }
    case "update_steps": {
      const steps = stepsOf(toolName, args);
      if (!steps) return "Updating steps";
      const total = steps.length;
      const done = steps.filter((s) => s.status === "done" || s.status === "skipped").length;
      const active = steps.find((s) => s.status === "in_progress");
      if (active) return clip(`Steps (${done}/${total}): ${active.title}`, 200);
      if (done === total) return `Steps (${done}/${total}): Done`;
      return `Steps (${done}/${total})`;
    }
    case "manage_task": {
      const action = firstLine(args, ["Action", "action"]);
      const id = firstLine(args, ["TaskId", "task_id", "id"]);
      const subject = firstLine(args, ["subject", "description"]);
      if (action === "list") return "Listing background tasks";
      if (action === "create") return subject ? clip(`Creating task: ${subject}`, 200) : "Creating task";
      if (action === "update") {
        if (id && subject) return clip(`Updating task ${id}: ${subject}`, 200);
        if (id) return `Updating task ${id}`;
      }
      if (action === "status" || action === "get") return id ? `Checking task ${id}` : "Checking background task";
      if (action === "send_input") return id ? `Sending input to task ${id}` : "Sending task input";
      if (action === "kill") return id ? `Stopping task ${id}` : "Stopping background task";
      return action ? `Task: ${action}` : "Managing task";
    }
    case "define_subagent": {
      const name = firstLine(args, ["Name", "name"]);
      return name ? `Defining subagent: ${name}` : "Defining subagent";
    }
    case "invoke_subagent": {
      const role = firstLine(args, ["description", "Role", "role", "TypeName", "type_name"]);
      return role ? clip(`Subagent: ${role}`, 200) : "Running subagent";
    }
    case "manage_subagents": {
      const action = firstLine(args, ["Action", "action"]);
      if (action === "list") return "Listing subagents";
      if (action === "kill") return "Stopping subagent";
      if (action === "kill_all") return "Stopping all subagents";
      if (action === "wait") return "Waiting on subagent";
      return action ? `Subagents: ${action}` : "Managing subagents";
    }
    case "send_message": {
      const to = firstLine(args, ["Recipient", "recipient", "to"]);
      return to ? clip(`Messaging ${to}`, 200) : "Sending message";
    }
    case "schedule": {
      const action = firstLine(args, ["action", "Action"]);
      if (action === "list") return "Listing schedules";
      if (action === "delete") {
        const id = firstLine(args, ["id", "job_id"]);
        return id ? `Deleting schedule ${id}` : "Deleting schedule";
      }
      const cron = firstLine(args, ["CronExpression", "cron_expression", "cron"]);
      const dur = Number.isInteger(args?.DurationSeconds) ? `${args.DurationSeconds}s` : Number.isInteger(args?.duration_seconds) ? `${args.duration_seconds}s` : "";
      const when = cron || dur;
      const prompt = firstLine(args, ["Prompt", "prompt", "reason"]);
      if (when && prompt) return clip(`Scheduling (${when}): ${prompt}`, 200);
      if (when) return `Scheduling (${when})`;
      if (prompt) return clip(`Scheduling: ${prompt}`, 200);
      return "Scheduling task";
    }
    case "run_workflow": {
      const desc = firstLine(args, ["Description", "description", "name"]);
      if (desc) return clip(`Workflow: ${desc}`, 200);
      const script = firstLine(args, ["ScriptPath", "script_path"]);
      return script ? `Workflow: ${shortPath(script)}` : "Running workflow";
    }
    case "swarm": {
      const action = firstLine(args, ["action", "Action"]);
      const name = firstLine(args, ["name", "Name"]);
      const title = firstLine(args, ["title", "Title"]);
      if (action === "status") return "Swarm: status";
      if (action === "models") return "Swarm: models";
      if (action === "title" && title) return clip(`Swarm: ${title}`, 200);
      if (action === "add") return name ? `Swarm: add ${name}` : "Swarm: add worker";
      if (action === "model") return name ? `Swarm: switch model (${name})` : "Swarm: switch model";
      if (action === "kill") return name ? `Swarm: stop ${name}` : "Swarm: stop worker";
      return action ? `Swarm: ${action}` : "Swarm";
    }
    default: {
      const desc = firstLine(args, ["description", "toolSummary"]);
      if (desc) return clip(desc, 200);
      if (typeof toolName === "string" && toolName.includes(":")) {
        const idx = toolName.indexOf(":");
        return clip(`${toolName.slice(0, idx)}: ${toolName.slice(idx + 1)}`, 200);
      }
      return toolName || "tool";
    }
  }
}
