#!/usr/bin/env node
// What pi's extension does when a question is interrupted, refused or asked
// again, which the end-to-end check cannot time. The CLI is a stand-in: it
// logs its calls and acts as the question's summary says.
import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import extension from "../crates/ryugu-cli/src/pi_extension.ts";

const dir = mkdtempSync(join(tmpdir(), "ryugu-pi-extension-"));
const calls = join(dir, "calls");
process.env.RYUGU_CLI = join(dir, "cli");
writeFileSync(process.env.RYUGU_CLI, `#!/bin/sh
said=$(cat)
echo "$*|$said" >>"${calls}"
case "$*|$said" in
  *--received*) exit 1 ;;
  *--request*) echo '{"answer":"late"}' ;;
  *early*) [ "$(grep -c early "${calls}")" = 1 ] && exec sleep 9
    echo '{"request_id":"q1"}'; echo '{"answer":"found"}' ;;
  *waits*) echo '{"request_id":"q1"}'; exec sleep 9 ;;
  *refused*) echo why >&2; exit 1 ;;
  *) echo '{"request_id":"q1"}'; echo '{"answer":"yes"}' ;;
esac
`);
chmodSync(process.env.RYUGU_CLI, 0o755);

function session() {
  rmSync(calls, { force: true });
  const handlers = {};
  extension({ on: (event, handler) => (handlers[event] ??= []).push(handler) });
  const ctx = { hasUI: true, ui: { notify() {} }, hasPendingMessages: () => false };
  const emit = async (type, event) => {
    let result;
    for (const handler of handlers[type]) result = await handler({ type, ...event }, ctx);
    return result;
  };
  const say = async (message) => {
    const text = JSON.stringify(message);
    const end = { outcome: "completed", toolResults: [], entries: [],
      message: { role: "assistant", content: [{ type: "text", text }] } };
    return (await emit("turn_end", end))?.entries.at(-1).content;
  };
  const interrupt = async (message) => {
    const abort = new AbortController();
    ctx.signal = abort.signal;
    const said = say(message);
    while (!existsSync(calls)) await sleep(20);
    await sleep(200); // For what the CLI prints after its call is logged.
    abort.abort();
    assert.equal(await said, undefined);
    ctx.signal = undefined;
    assert.match((await emit("before_agent_start")).message.content, /was interrupted/);
  };
  return { emit, say, interrupt };
}
const ask = (summary) => ({ ryugu: "question", summary });
const wait = { ryugu: "wait" };
const keys = () => [...readFileSync(calls, "utf8").matchAll(/--key (\S+)/g)].map((m) => m[1]);

// Cut short before its ID came, a question is sent again with its key.
let pi = session();
await pi.interrupt(ask("early"));
assert.match(await pi.say(wait), /found/);
assert.equal(keys().length, 2);
assert.equal(keys()[0], keys()[1]);

// A refused question does not take the place of the one that is open.
pi = session();
await pi.interrupt(ask("waits"));
assert.match(await pi.say(ask("refused")), /not accepted \(why\)/);
assert.match(await pi.say(wait), /late/);

// Asked again after its answer, a question is a new one, even while Ryugu
// does not know that the answer came.
pi = session();
await pi.say(ask("again?"));
await pi.emit("turn_start");
assert.match(await pi.say(ask("again?")), /yes/);
assert.equal(new Set(keys()).size, 2);

rmSync(dir, { recursive: true });
console.log("PI EXTENSION OK");
