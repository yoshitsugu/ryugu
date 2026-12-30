#!/usr/bin/env node
// Fake pi for scripts/pi-relay-e2e.sh: loads the extension given with -e and
// ends one turn after another with the replies that FAKE_PI_TURNS, a JSON
// object, has for the task's title, going on only when the extension asks for
// it. The events are those of pi 0.87 and later, cut to what the extension
// reads. What the session would hold is written to <title>.log in
// FAKE_PI_LOGS, a JSON object a line, the last one once it goes on no more.
import { appendFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const args = process.argv.slice(2);
const title = /^You are a Ryugu worker. Task: (.*)$/m.exec(args.at(-1))[1];
const log = (entry) =>
  appendFileSync(`${process.env.FAKE_PI_LOGS}/${title}.log`, JSON.stringify(entry) + "\n");
const handlers = {};
const pi = { on: (event, handler) => (handlers[event] ??= []).push(handler) };
const { default: extension } = await import(pathToFileURL(args[args.indexOf("-e") + 1]).href);
extension(pi);

const ctx = {
  hasUI: false,
  signal: new AbortController().signal,
  hasPendingMessages: () => false,
};
const emit = async (type, event = {}) => {
  let entries = [{ type: "custom", customType: "of-another-extension" }];
  let goOn = false;
  for (const handler of handlers[type] ?? []) {
    const result = await handler({ type, ...event, entries, continue: goOn }, ctx);
    entries = result?.entries ?? entries;
    goOn = result?.continue ?? goOn;
  }
  return { entries, goOn };
};

await emit("before_agent_start");
for (const text of JSON.parse(process.env.FAKE_PI_TURNS)[title]) {
  await emit("turn_start");
  log({ said: text });
  const { entries, goOn } = await emit("turn_end", {
    outcome: "completed",
    toolResults: [],
    message: { role: "assistant", stopReason: "stop", content: [{ type: "text", text }] },
  });
  entries.forEach(log);
  if (!goOn) break;
}
log({ ended: true });
