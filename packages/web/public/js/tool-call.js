/** The line for a running tool call: the call itself, never what came back. */
export function toolCall(toolName, args) {
  if (toolName === "ask") return "Asking you";
  // pi's file tools (read, edit, write): which, and on what.
  if (toolName !== "bash") return [toolName || "tool", args && typeof args.path === "string" ? args.path : ""].join(" ").trim();
  const command = args && typeof args.command === "string" ? args.command.replace(/\s+/gu, " ").trim() : "";
  return "$ " + (command.length > 1200 ? command.slice(0, 1199) + "…" : command || "…");
}
