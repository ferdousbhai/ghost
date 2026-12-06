/** The line for a tool call: the call itself, never what came back. The model has two tools. A `bash` call is
 * shown by its description, what the model says it does in plain words, and by its command when it has none. */
export function toolCall(toolName, args) {
  if (toolName === "question") return "Asking you";
  if (toolName !== "bash") return toolName || "tool";
  const one = (key) => (args && typeof args[key] === "string" ? args[key].replace(/\s+/gu, " ").trim() : "");
  const said = one("description");
  if (said) return said.length > 200 ? said.slice(0, 199) + "…" : said;
  const command = one("command");
  return "$ " + (command.length > 1200 ? command.slice(0, 1199) + "…" : command || "…");
}
