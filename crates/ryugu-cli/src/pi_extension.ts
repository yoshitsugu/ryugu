// Loaded into pi by `ryugu-cli worker --agent pi`. pi has no approval
// prompts or hooks of its own, so this asks `ryugu-cli` about every tool
// call (it lets reading and workspace writes through and takes the rest
// to the Ryugu Inbox), and tells Ryugu when an interactive session
// starts and when it has nothing left to do.
import { spawn } from "node:child_process";

export default function (pi: any) {
  const cli = process.env.RYUGU_CLI ?? "ryugu-cli";
  const run = (args: string[], input: string) =>
    new Promise<string>((done) => {
      // stderr would draw over pi's own screen.
      const child = spawn(cli, args, { stdio: ["pipe", "pipe", "ignore"] });
      let out = "";
      child.stdout.on("data", (chunk) => (out += chunk));
      child.on("error", () => done(""));
      child.on("close", () => done(out));
      child.stdin.on("error", () => {});
      child.stdin.end(input);
    });

  if (process.env.RYUGU_PI_INTERACTIVE === "1") {
    pi.on("session_start", () => run(["session-start-hook", "--agent", "pi"], "{}"));
    // Not agent_end: pi may still retry or take a queued message.
    pi.on("agent_settled", () => run(["stop-hook"], "{}"));
  }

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
