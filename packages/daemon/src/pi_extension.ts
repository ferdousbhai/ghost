// What makes pi answer as the ghost (`pi_turn.rs`): the ghost's prompt and
// none of pi's, the ghost's two tools and none of pi's, and no compaction.
import { createBashTool, createEditTool, createReadTool, createWriteTool } from "@earendil-works/pi-coding-agent";
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { isAbsolute, relative, resolve } from "node:path";

export default function (pi: any) {
  // Read once and then gone: what the ghost runs in its shell inherits pi's environment.
  const take = (name: string) => {
    const value = process.env[name];
    delete process.env[name];
    return value;
  };
  const endpoint = take("GHOST_PI_ENDPOINT");
  const key = take("GHOST_PI_KEY");
  const model = take("GHOST_PI_MODEL");
  const context = Number(take("GHOST_PI_CONTEXT"));
  const seen = take("GHOST_PI_SEEN");
  const probe = take("GHOST_PI_PROBE");
  const resume = take("GHOST_PI_RESUME");
  const handoff = take("GHOST_PI_HANDOFF");
  const notes = take("GHOST_PI_NOTES");
  const prompt = readFileSync(take("GHOST_PI_PROMPT")!, "utf8");
  const tools = JSON.parse(readFileSync(take("GHOST_PI_TOOLS")!, "utf8"));

  // A model on this machine, where ghostd names one; else pi's own.
  if (endpoint) {
    pi.registerProvider("ghost", {
      baseUrl: endpoint,
      apiKey: key,
      api: "openai-completions",
      models: [
        {
          id: model,
          name: model,
          reasoning: true,
          input: ["text"],
          cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
          contextWindow: context,
          maxTokens: context,
        },
      ],
    });
  }
  // A model on this machine is never handed its own reasoning back, in a turn or after it: the conversation as ghostd
  // replays it has none, and the server reads again whatever differs. A model of pi's own keeps what it needs.
  if (endpoint) {
    // Nor is an answer given a length: pi sets one from its own guess at the room left, which near a full
    // context is next to none; the model's server knows its context and ends an answer there itself.
    pi.on("before_provider_request", (event: any) => {
      const { max_completion_tokens: _guessed, max_tokens: _too, ...payload } = event.payload;
      return payload;
    });
  }
  // What the model is sent of the conversation. A model on this machine is never handed its own reasoning back
  // (above). A pass that goes on from the owner's answer to a question was started on a prompt of ghostd's only
  // because pi starts on one: the model is sent the conversation up to that answer, and not the prompt.
  pi.on("context", (event: any, ctx: any) => {
    let messages = event.messages;
    const last = messages[messages.length - 1];
    const said = (message: any) => (typeof message?.content === "string" ? message.content : (message?.content ?? []).map((part: any) => part.text ?? "").join(""));
    if (resume && last?.role === "user" && said(last).trim() === resume) messages = messages.slice(0, -1);
    if (endpoint) {
      messages = messages.map((message: any) =>
        message.role === "assistant" ? { ...message, content: message.content.filter((part: any) => part.type !== "thinking") } : message,
      );
    }
    // A model cannot see how full its context is: past three quarters it is told, after everything else, so
    // nothing it has already read changes.
    const usage = ctx?.getContextUsage?.();
    const room = ctx?.model?.contextWindow;
    const full = handoff && usage?.tokens && room && usage.tokens >= (room * 3) / 4;
    if (full) {
      const told = { type: "text", text: `Your context is ${Math.round((usage.tokens / room) * 100)}% full. Hand off now with the handoff tool.` };
      const end = messages[messages.length - 1];
      messages =
        end?.role === "user" && Array.isArray(end.content)
          ? [...messages.slice(0, -1), { ...end, content: [...end.content, told] }]
          : [...messages, { role: "user", content: [told], timestamp: Date.now() }];
    }
    return resume || endpoint || full ? { messages } : undefined;
  });
  // Which model answers, for ghostd to name and to bound the conversation by; asked only that, pi ends here.
  pi.on("session_start", (_event: any, ctx: any) => {
    const model = ctx.model;
    if (seen && model) writeFileSync(seen, JSON.stringify({ name: model.name || model.id, context: model.contextWindow }));
    if (probe) process.exit(0);
  });
  pi.on("before_agent_start", (event: any) => {
    event.systemPromptOptions.forceSystemPrompt = prompt;
  });
  // A conversation that outgrows the model is ghostd's to hand off.
  pi.on("session_before_compact", () => ({ cancel: true }));

  const text = (text: string) => [{ type: "text", text }];

  // A handoff's own pass keeps the ghost's notes and does nothing else: pi's read, edit and write, on the files of
  // the notes' directory alone, declared with no description (their names and parameters say what they are, and
  // every declared word is sent with every request). It has no shell, no question and no handoff.
  if (notes) {
    const inside = (path: unknown) => {
      if (typeof path !== "string" || !path.trim()) throw new Error("The path names no file.");
      const whole = resolve(notes, path);
      const under = relative(notes, whole);
      if (!under || under.startsWith("..") || isAbsolute(under)) throw new Error(`Only the files of ${notes} can be read or written here.`);
      return whole;
    };
    // A schema as pi declares it, without the words that describe it.
    const bare = (schema: any): any =>
      Array.isArray(schema)
        ? schema.map(bare)
        : schema && typeof schema === "object"
          ? Object.fromEntries(Object.entries(schema).filter(([key, value]) => key !== "description" || typeof value !== "string").map(([key, value]) => [key, bare(value)]))
          : schema;
    for (const tool of [createReadTool(notes), createEditTool(notes), createWriteTool(notes)] as any[]) {
      pi.registerTool({
        name: tool.name,
        label: tool.name,
        description: "",
        parameters: bare(tool.parameters),
        async execute(id: string, params: any, signal: any, onUpdate: any) {
          const path = inside(params?.path);
          // A document written empty is deleted: there is no shell to remove it with.
          if (tool.name === "write" && typeof params.content === "string" && !params.content.trim()) {
            if (existsSync(path)) rmSync(path);
            return { content: text("Deleted."), details: undefined };
          }
          return tool.execute(id, { ...params, path }, signal, onUpdate);
        },
      });
    }
    return;
  }

  const declared = (name: string) => tools.find((tool: any) => tool.function.name === name).function;

  // pi's shell, declared as the ghost declares it. What a command printed is
  // someone else's words, so it goes inside <output> (`turn::printed`).
  const bash = createBashTool(process.cwd());
  const printed = (output: string) => `<output>\n${output.replace(/<\/(?=output)/gi, "<\\/")}\n</output>`;
  pi.registerTool({
    name: "bash",
    label: "bash",
    description: declared("bash").description ?? "",
    parameters: declared("bash").parameters,
    async execute(id: string, params: any, signal: any, onUpdate: any) {
      if (typeof params?.command !== "string" || !params.command.trim()) {
        throw new Error('The arguments were not {"command": "…"}; nothing was run.');
      }
      let result;
      try {
        result = await bash.execute(id, { command: params.command }, signal, onUpdate);
      } catch (error: any) {
        throw new Error(printed(String(error?.message ?? error)));
      }
      const said = result.content.map((part: any) => part.text ?? "").join("");
      return { ...result, content: text(printed(said)), structuredContent: undefined };
    },
  });

  // pi's `question` tool in its shape. ghostd puts the question to the owner when this returns, and ends the
  // turn; the owner's answer comes back as this call's result when the next pass starts.
  pi.registerTool({
    name: "question",
    label: "question",
    description: declared("question").description,
    parameters: declared("question").parameters,
    async execute(_id: string, params: any) {
      const question = typeof params?.question === "string" ? params.question.trim() : "";
      if (!question) {
        throw new Error('The arguments were not {"question": "…", "options": [{"label": "…"}]}; nothing was asked.');
      }
      const options = (Array.isArray(params.options) ? params.options : []).filter((option: any) => typeof option?.label === "string" && option.label.trim());
      if (options.length === 0) {
        throw new Error("Error: No options provided");
      }
      return { content: text("Asked."), details: undefined, terminate: true };
    },
  });

  // The model asks for a handoff itself. ghostd has one written in the background once the turn ends: a pass of
  // its own that keeps the topic documents and writes the note. That pass has no such tool.
  if (handoff) {
    pi.registerTool({
      name: "handoff",
      label: "handoff",
      description: declared("handoff").description,
      parameters: declared("handoff").parameters,
      async execute() {
        return { content: text("A handoff will be written when this turn ends."), details: undefined };
      },
    });
  }
}
