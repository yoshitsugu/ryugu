#!/usr/bin/env node
// Fake pi for scripts/pi-relay-e2e.sh: loads the extension given with -e and
// ends one turn after another with the replies in FAKE_PI_TURNS, a JSON array,
// going on only when the extension asks for it. The events are those of
// pi 0.87 and later, cut to what the extension reads. What the session would
// hold is written to FAKE_PI_LOG, a JSON object a line.
import { appendFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const args = process.argv.slice(2);
const log = (entry) => appendFileSync(process.env.FAKE_PI_LOG, JSON.stringify(entry) + "\n");
const handlers = {};
const pi = { on: (event, handler) => (handlers[event] ??= []).push(handler) };
const { default: extension } = await import(pathToFileURL(args[args.indexOf("-e") + 1]).href);
extension(pi);

const ctx = {
  hasUI: false,
  cwd: process.cwd(),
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

log({ prompt: args.at(-1) });
await emit("before_agent_start");
for (const text of JSON.parse(process.env.FAKE_PI_TURNS)) {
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
