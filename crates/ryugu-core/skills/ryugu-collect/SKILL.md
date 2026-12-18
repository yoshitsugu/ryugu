---
name: ryugu-collect
description: How a Ryugu collection task reports what it found as TODO candidates, and how it tells Ryugu that an awaited reply arrived. Use when a Ryugu task brief asks for TODO candidates, mentions `ryugu-cli todo-candidates` or `ryugu-cli todo-waits`, or says to follow the ryugu-collect skill.
---

# How to report what you found

Report every item that needs the user's action as one JSON array (at most 100 items), then pipe it once to `ryugu-cli todo-candidates --file -`. Do not use todo-add, and do not read, edit or close existing TODOs: Ryugu matches each candidate by external_ids and decides what changes.

Each candidate:

```json
{"external_ids":["slack:TEAM/CHANNEL/TS"],"title":"...","body":"Markdown detail","priority":"A|B|C","links":["https://..."],"update":"what is new since last time","new_activity":true}
```

- external_ids (required): stable IDs of the source item, the same on every run, such as "github:owner/repo#12", "jira:SITE/ABC-123", "slack:TEAM/CHANNEL/TS", "gmail:THREAD_ID". List every ID when one action appears in several places.
- title, body, priority: used only when the TODO is new. An existing TODO keeps what the user wrote.
- update: a short dated note of what changed. It is appended to an existing TODO once.
- reply: run `ryugu-cli todo-waits` first. It prints the threads the user is waiting on as {"external_id","last_seen"} or, when no message is known yet, {"external_id","since"} with a local time. Check only the threads in sources this task reads and ignore the rest; a thread of another source is not an open issue. For each, look for messages written by someone other than the user after last_seen (or after since). If there is one, report a candidate with exactly that external_id, "reply":{"last_seen":"ID of the newest such message"} and the gist of the reply in update; never report an ID older than the one todo-waits gave. Report an awaited thread only this way, and nothing for it without a new reply.
- new_activity: true only when someone else acted on the item after the previous run. A TODO the user already closed is then shown to them as a candidate to reopen; it is never reopened for them.

Report only what is in the sources. Never put credentials, tokens or private session URLs in a candidate. Then finish with `ryugu-cli report-result`. When every source was read and the candidates were accepted, pass `--open-issues none`: that run is filed away without asking the user to review it. If a source could not be read or the candidates were rejected, say which and why in --open-issues instead. Send nothing to anyone: this task only reads.
