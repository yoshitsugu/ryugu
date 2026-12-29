// Loaded into pi by `ryugu-cli worker --agent pi`. pi has no approval
// prompts or hooks of its own, so this asks `ryugu-cli` about every tool
// call (it lets reading and workspace writes through and takes the rest
// to the Ryugu Inbox), and tells Ryugu when an interactive session
// starts and when it has nothing left to do.
//
// It also carries the worker's questions and its report, which end a turn
// as one JSON object (`worker_prompt` in main.rs tells the model so). They
// are not a command or a tool: a confined shell may reach neither Ryugu's
// socket nor its credentials, and an extension that confines pi may refuse
// tools it does not know.
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { isDeepStrictEqual } from "node:util";

// How often the model is asked to try again before Ryugu takes a message.
// Without an end, a model that never gets it right would go on for ever.
const NOTES = 3;

/** The one JSON object `text` holds, with or without a code fence around it. */
function relayMessage(text: string): any {
  const fenced = /^```[^\n]*\n([\s\S]*)\n```$/.exec(text.trim());
  try {
    const message = JSON.parse(fenced ? fenced[1] : text);
    return message?.ryugu === undefined ? undefined : message;
  } catch {
    return undefined;
  }
}

/** The JSON objects `pi-relay` printed, one a line, as one. */
function relayReply(out: string): any {
  const reply = {};
  for (const line of out.split("\n")) {
    try {
      Object.assign(reply, JSON.parse(line));
    } catch {
      // A wait cut short may leave half a line.
    }
  }
  return reply;
}

export default function (pi: any) {
  const cli = process.env.RYUGU_CLI ?? "ryugu-cli";
  const interactive = process.env.RYUGU_PI_INTERACTIVE === "1";
  const run = (args: string[], input: string, signal?: AbortSignal) =>
    new Promise<{ ok: boolean; out: string; err: string }>((done) => {
      // Not inherited: stderr would draw over pi's own screen.
      const child = spawn(cli, args, { signal, stdio: ["pipe", "pipe", "pipe"] });
      let out = "";
      let err = "";
      child.stdout.setEncoding("utf8").on("data", (chunk) => (out += chunk));
      child.stderr.setEncoding("utf8").on("data", (chunk) => (err += chunk));
      child.on("error", (error) => (err ||= String(error)));
      // Not at an error: what the child printed before an abort still comes.
      child.on("close", (code) => done({ ok: code === 0, out, err: err.trim() }));
      child.stdin.on("error", () => {});
      child.stdin.end(input);
    });

  if (interactive) {
    pi.on("session_start", () => run(["session-start-hook", "--agent", "pi"], "{}"));
    // Not agent_end: pi may still retry or take a queued message.
    pi.on("agent_settled", () => run(["stop-hook"], "{}"));
  }

  let reported = false;
  // Questions whose answer the session does not have yet, the last one asked
  // at the end. One cut short before Ryugu's reply has no ID; sent again, its
  // key finds the card.
  const open: { message: any; key: string; id?: string }[] = [];
  const settle = (question: any) => {
    if (open.includes(question)) open.splice(open.indexOf(question), 1);
  };
  // The one whose answer was handed to pi at the end of the last turn, and
  // whether a wait was cut short.
  let handed: (typeof open)[number] | undefined;
  let interrupted = false;
  // Questions whose answer the session has and Ryugu does not know of yet.
  const receipts: string[] = [];
  let sending = false;
  let notesLeft = NOTES;

  // pi's notices go nowhere without a screen; stderr is in the run's output.
  const complain = (ctx: any, text: string) =>
    ctx.hasUI ? ctx.ui.notify(`Ryugu: ${text}`, "error") : console.error(`Ryugu: ${text}`);

  pi.on("before_agent_start", () => {
    // The operator is back at the prompt, or pi did not go on after the answer.
    const missed = interrupted || handed;
    interrupted = false;
    handed = undefined;
    notesLeft = NOTES;
    if (!missed) return;
    return {
      message: {
        customType: "ryugu-note",
        content: "Ryugu: the wait for your last question was interrupted. " +
          'End a turn with only {"ryugu":"wait"} to get its Inbox answer, unless it is settled by now.',
        display: true,
      },
    };
  });

  // pi writes what a turn's end adds before it starts the next turn, so only
  // now does the session have the answer.
  pi.on("turn_start", () => {
    if (handed) {
      receipts.push(handed.id!);
      settle(handed);
      handed = undefined;
    }
    void sendReceipts();
  });
  const sendReceipts = async () => {
    if (sending) return;
    sending = true;
    while (receipts.length > 0) {
      const { ok } = await run(["pi-relay", "--request", receipts[0], "--received"], "");
      if (!ok) break;
      receipts.shift();
    }
    sending = false;
  };

  pi.on("turn_end", async (event: any, ctx: any) => {
    const { message } = event;
    if (ctx.signal?.aborted || message.role !== "assistant") return;
    if (event.outcome === undefined) {
      if (event.toolResults.length > 0) return;
      complain(ctx, "questions and reports need pi 0.87 or newer.");
      return;
    }
    if (event.outcome !== "completed") return;

    const goOn = (customType: string, content: string) => ({
      continue: true,
      entries: [...event.entries, { type: "custom_message", customType, content, display: true }],
    });
    const note = (text: string) => {
      if (notesLeft-- > 0) return goOn("ryugu-note", `Ryugu: ${text}`);
      complain(ctx, text);
    };

    const said = message.content
      .filter((block: any) => block.type === "text")
      .map((block: any) => block.text)
      .join("\n");
    const relayed = relayMessage(said);
    if (reported) {
      if (relayed) complain(ctx, "this task was reported already, so nothing was delivered.");
      return;
    }
    if (event.toolResults.length > 0) {
      return relayed && note("nothing was delivered, since the turn also called a tool. Send it in a turn of its own.");
    }
    if (!relayed) {
      // At its prompt a session may just be talking with the operator. A run
      // without one ends here, and as failed if nothing was reported.
      if (event.continue || ctx.hasPendingMessages() ||
          (interactive && !/"ryugu"\s*:/.test(said))) return;
      return note(
        "nothing was delivered. End the turn with only one valid JSON object, " +
          "a question or the result, as your rules describe.",
      );
    }

    const waits = relayed.ryugu === "wait";
    // A new key even for a question that was answered before: it is a new one.
    const question = waits ? open.at(-1)
      : relayed.ryugu === "question"
        ? open.find((other) => isDeepStrictEqual(other.message, relayed)) ??
          { message: relayed, key: randomUUID() } as typeof handed
        : undefined;
    if (waits && !question) return note("no question is waiting for an answer.");
    const id = waits ? question!.id : undefined;
    const { out, err } = await run(
      ["pi-relay", ...(id ? ["--request", id] : question ? ["--key", question.key] : [])],
      id ? "" : JSON.stringify(question?.message ?? relayed),
      ctx.signal,
    );
    const reply = relayReply(out);
    if (reply.request_id) {
      question!.id = reply.request_id;
      notesLeft = NOTES;
    }
    if (question) {
      settle(question);
      if (question.id || reply.away || ctx.signal?.aborted) open.push(question);
    }
    if (reply.reported) {
      reported = true;
      return;
    }
    if (reply.stopped || ctx.signal?.aborted) {
      interrupted = open.length > 0;
      if (reply.stopped) complain(ctx, `${reply.stopped}. What was said is in the work log.`);
      return;
    }
    if (reply.closed) {
      settle(question);
      return note(
        "the question was closed without an answer, as when Ryugu restarts. " +
          "Ask again if the decision is still needed, or report what is blocked.",
      );
    }
    if (reply.answer === undefined) {
      return note(
        question?.id
          ? `the wait for the answer failed (${err}). End a turn with only {"ryugu":"wait"} to wait again.`
          : `the message was not accepted (${err}). Correct it and send it again.`,
      );
    }
    handed = question;
    return goOn("ryugu-answer", `Ryugu Inbox answer (not permission): ${reply.answer}`);
  });

  if (process.env.RYUGU_PI_APPROVALS === "0") return;

  pi.on("tool_call", async (event: any, ctx: any) => {
    const { out } = await run(
      ["permission-hook", "--agent", "pi"],
      JSON.stringify({ tool_name: event.toolName, tool_input: event.input, cwd: ctx.cwd }),
    );
    let reply: any;
    try {
      reply = JSON.parse(out);
    } catch {
      // No answer is no approval.
    }
    if (reply?.decision === "allow") return;
    return { block: true, reason: reply?.reason ?? "No answer from the Ryugu Inbox." };
  });
}
