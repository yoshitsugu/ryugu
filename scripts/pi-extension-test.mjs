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
  *--received*) [ "$(grep -c -- --received "${calls}")" -gt 1 ]; exit ;;
  *--request*) echo '{"answer":"late"}' ;;
  *stopped*) echo '{"stopped":"no","away":false}' ;;
  *away*) [ "$(grep -c away "${calls}")" = 1 ] && echo '{"stopped":"no","away":true}' && exit
    echo '{"request_id":"q2"}'; echo '{"answer":"back"}' ;;
  *early*) [ "$(grep -c early "${calls}")" = 1 ] && echo waiting >>"${calls}" && exec sleep 9
    echo '{"request_id":"q1"}'; echo '{"answer":"found"}' ;;
  *waits*) echo '{"request_id":"q1"}'; echo waiting >>"${calls}"; exec sleep 9 ;;
  *closed*) echo '{"request_id":"q1"}'; echo '{"closed":true}' ;;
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
    while (!(existsSync(calls) && readFileSync(calls, "utf8").endsWith("waiting\n"))) await sleep(20);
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
assert.match(await pi.say({ summary: "early", ryugu: "question" }), /found/);
assert.equal(keys().length, 3);
assert.equal(new Set(keys()).size, 1);

// A refused question does not take the place of the one that is open.
pi = session();
await pi.interrupt(ask("waits"));
assert.match(await pi.say(ask("refused")), /not accepted \(why\)/);
assert.equal(await pi.say(ask("stopped")), undefined);
assert.match(await pi.say(wait), /late/);

// One that Ryugu may have taken is asked for first, and then the other.
pi = session();
await pi.interrupt(ask("waits"));
assert.equal(await pi.say(ask("away")), undefined);
assert.match(await pi.say(wait), /back/);
assert.equal(keys()[1], keys()[2]);
await pi.emit("turn_start");
assert.match(await pi.say(wait), /late/);
await pi.emit("turn_start");
assert.match(await pi.say(wait), /no question is waiting/);

// Asked again after its answer, a question is a new one, even while Ryugu
// does not know that the answer came.
pi = session();
await pi.say(ask("again?"));
await pi.emit("turn_start");
assert.match(await pi.say(ask("again?")), /yes/);
assert.equal(new Set(keys()).size, 2);

// A run whose question was closed ends, and does not ask again.
pi = session();
assert.equal(await pi.say(ask("closed")), undefined);
assert.match(await pi.say(wait), /no question is waiting/);

// The session has an answer even if pi stopped after it. A receipt that did
// not get through is sent again, and only until it did.
pi = session();
await pi.say(ask("stops here"));
assert.equal(await pi.emit("before_agent_start"), undefined);
const receipts = () => readFileSync(calls, "utf8").split("--received").length - 1;
const turns = async (enough) => {
  for (let i = 0; i < 100 && !enough(); i++) {
    await pi.emit("turn_start");
    await sleep(20);
  }
};
await turns(() => receipts() >= 2);
assert.equal(receipts(), 2);
let more = 10;
await turns(() => more-- === 0);
assert.equal(receipts(), 2);

rmSync(dir, { recursive: true });
console.log("PI EXTENSION OK");
