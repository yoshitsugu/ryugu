// Loaded into pi by `ryugu-cli worker --agent pi`. pi has no approval
// prompts or hooks of its own, so this asks the Ryugu Inbox before a
// tool acts outside the workspace, and tells Ryugu when an interactive
// session starts and when it has nothing left to do.
import { spawn } from "node:child_process";
import { isAbsolute, relative, resolve } from "node:path";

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

  const inWorkspace = (cwd: string, path: unknown) => {
    if (typeof path !== "string" || path.startsWith("~")) return false;
    const fromCwd = relative(cwd, resolve(cwd, path));
    return fromCwd === "" || (!fromCwd.startsWith("..") && !isAbsolute(fromCwd));
  };
  const readOnly = new Set(["read", "grep", "find", "ls"]);
  // Ryugu's tokens and settings: with them a worker could answer its
  // own approval requests.
  const home = process.env.HOME ?? "";
  const guarded = [
    process.env.RYUGU_STATE_DIR ?? resolve(home, ".local/state/ryugu"),
    resolve(home, ".config/ryugu"),
  ];
  const isGuarded = (cwd: string, path: unknown) => {
    if (typeof path !== "string") return false;
    const full = resolve(cwd, path.startsWith("~") ? home + path.slice(1) : path);
    return guarded.some((dir) => !relative(dir, full).startsWith(".."));
  };

  pi.on("tool_call", async (event: any, ctx: any) => {
    const tool = event.toolName;
    if (isGuarded(ctx.cwd, event.input?.path)) {
      return { block: true, reason: "Ryugu's own files are not available to workers." };
    }
    if (readOnly.has(tool)) return;
    if ((tool === "write" || tool === "edit") && inWorkspace(ctx.cwd, event.input?.path)) return;
    // Everything else, a shell command or a tool this file does not
    // know, can reach beyond the workspace.
    const answer = await run(
      ["permission-hook"],
      JSON.stringify({ tool_name: tool, tool_input: event.input }),
    );
    let decision: any;
    try {
      decision = JSON.parse(answer).hookSpecificOutput.decision;
    } catch {
      // No answer is no approval.
    }
    if (decision?.behavior === "allow") return;
    return { block: true, reason: decision?.message ?? "Not approved in the Ryugu Inbox." };
  });
}
