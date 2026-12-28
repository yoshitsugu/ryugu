# Rex Phase-0 spike procedure

Purpose: verify on a real Rex server whether Ryugu's real workers can run
on Rex. If verified, implement the real Rex backend in `rex-adapter`.

## Prerequisites

- A Rex server is running on this machine (`rex version` succeeds)
- `python3` is available (used to extract block_id)

## Running

```bash
cd spike/rex
./run-spike.sh
```

It takes about 10 seconds. It creates one session named
`ryugu-spike-<random>`, runs `fake-agent.sh` (reports working →
blocked(permission) via OSC 7501, waits for one line of input, then exits
with done), sends an answer, and finally kills the session. It touches
nothing else.

## Reading the results

`ryugu-rex-spike-<timestamp>/summary.txt` lists PASS/FAIL entries. The
`.tar.gz` with the same name is the report for sharing. Its contents are
as follows.

- `version.txt` / `api-version.json`: Rex and API revision
- `api-list.json`: schemas of all methods (for binding generation)
- `session-view.json`: the actual shape of the session structure
- `events.jsonl`: the actual shape of OSC 7501 state-change events
- `program-status.json`: the actual shape of
  `com.superlogical.terminal.program_status`
- `capture-*.txt`: screen captures when blocked and when done
- `claude-version.txt`: presence and version of Claude Code

Check the contents before sharing. It does not read personal file contents
or settings, but session names and paths may be included.

## Questions this spike answers

1. Can session creation, screen capture, input sending, and exit detection
   be completed via the CLI/API?
2. Can OSC 7501 blocked (kind=permission, with msg) be received as an
   event? (This becomes the input for Inbox cards.)
3. Can the current state be queried later with `program_status`?
   (Usable for reconciliation on daemon restart.)
4. What is the API revision? (Needed to pin the supported range.)

## Next implementation (after the spike passes)

The design memo is `../../docs/application-structure.md`.
Key points: one Rex block per attempt, state via OSC 7501 events,
structured cards remain authoritative via `ryugu-cli ask-human`, and
permission answers go through the Claude Code hook rather than key sends.
