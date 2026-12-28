// Loaded into pi by `ryugu-cli worker --agent pi`. pi has no approval
// prompts or hooks of its own, so this asks `ryugu-cli` about every tool
// call (it lets reading and workspace writes through and takes the rest
// to the Ryugu Inbox), and tells Ryugu when an interactive session
// starts and when it has nothing left to do.
import { spawn } from "node:child_process";

export default function (pi: any) {
  const cli = process.env.RYUGU_CLI ?? "ryugu-cli";
  const run = (args: string[], input: string, signal?: AbortSignal) =>
    new Promise<string>((done) => {
      // stderr would draw over pi's own screen.
      const child = spawn(cli, args, { signal, stdio: ["pipe", "pipe", "ignore"] });
      let out = "";
      child.stdout.setEncoding("utf8").on("data", (chunk) => (out += chunk));
      child.on("error", () => done(""));
      child.on("close", (code) => done(code === 0 ? out : ""));
      child.stdin.on("error", () => {});
      child.stdin.end(input);
    });

  if (process.env.RYUGU_PI_INTERACTIVE === "1") {
    pi.on("session_start", () => run(["session-start-hook", "--agent", "pi"], "{}"));
    // Not agent_end: pi may still retry or take a queued message.
    pi.on("agent_settled", () => run(["stop-hook"], "{}"));
  }

  let reported = false;
  pi.on("turn_end", async (event: any, ctx: any) => {
    const { message } = event;
    if (reported || ctx.signal?.aborted || event.outcome !== "completed" ||
        message.role !== "assistant" || message.stopReason !== "stop" ||
        event.toolResults.length > 0) return;

    const blocks = message.content.filter((block: any) => block.type !== "thinking");
    if (blocks.length !== 1 || blocks[0].type !== "text") return;
    const text = blocks[0].text;
    let action;
    try {
      action = JSON.parse(text)?.ryugu;
    } catch {
      return;
    }
    if (action !== "question" && action !== "result") return;

    const output = await run(["pi-relay"], text, ctx.signal);
    if (ctx.signal?.aborted) return;
    if (!output) {
      ctx.ui.notify("Ryugu could not confirm delivery. Check the Inbox and task status.", "error");
      return;
    }
    if (action === "result") {
      reported = true;
      return;
    }
    return {
      continue: true,
      entries: [{
        type: "custom_message",
        customType: "ryugu-answer",
        content: "Ryugu Inbox answer (not permission): " + JSON.parse(output),
        display: true,
      }],
    };
  });

  if (process.env.RYUGU_PI_APPROVALS === "0") return;

  pi.on("tool_call", async (event: any, ctx: any) => {
    const answer = await run(
      ["permission-hook", "--agent", "pi"],
      JSON.stringify({ tool_name: event.toolName, tool_input: event.input, cwd: ctx.cwd }),
    );
    let reply: any;
    try {
      reply = JSON.parse(answer);
    } catch {
      // No answer is no approval.
    }
    if (reply?.decision === "allow") return;
    return { block: true, reason: reply?.reason ?? "No answer from the Ryugu Inbox." };
  });
}
