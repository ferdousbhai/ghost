// The eval's bash-only side (`run.py`): pi's shell declared with no description
// and one parameter, as Ghost declared it before it took pi's own tools.
import { createBashTool } from "@earendil-works/pi-coding-agent";

export default function (pi: any) {
  const bash = createBashTool(process.cwd());
  pi.registerTool({
    name: "bash",
    label: "bash",
    description: "",
    parameters: { type: "object", properties: { command: { type: "string" } }, required: ["command"] },
    execute: (id: string, params: any, signal: any, onUpdate: any) => bash.execute(id, { command: params.command }, signal, onUpdate),
  });
}
