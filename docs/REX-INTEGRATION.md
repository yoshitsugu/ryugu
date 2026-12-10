# Rex integration design notes

This design is based on the integration target's public specification. The
exact shapes will be confirmed from spike reports under `spike/rex/`. The API
is in beta and may change, so pin the revision and isolate it behind an
adapter layer.

## Mapping

| Ryugu | Rex |
|---|---|
| worker | persistent session (label `ryugu-worker-<worker-short>`) |
| attempt | terminal block (label `agent-<attempt-short>`) |
| sidecar | terminal block (label `sidecar-<name>`, split below the agent block) |
| worker startup | `rex run -s <session> --cwd <worktree> --label ... -- <agent argv>` |
| agent_state | OSC 7501: working/blocked(kind)/done/error/idle |
| screen capture | `rex capture -b <block> --trim` (for DETAIL and troubleshooting) |
| input | `rex send --submit` (for follow-up instructions, not permission answers) |
| exit detection | `terminal.child_exited` event (with `exit_code`) |
| cancellation | send `ctrl+c` to the agent block; if it does not respond, close only that block and keep the session and sidecars |
| restart reconciliation | check existence and state with `session.list`, `session.view`, and `program_status` |

## Principles (keeping the plan v2 detection and response priority)

1. Structured cards from `ryugu-cli ask-human` remain authoritative. Use the
   OSC 7501 blocked state to detect that a worker is stopped and to provide
   supplementary Inbox display. Its `msg` is a short base64 string and does
   not contain enough material for a decision.
2. Do not close a permission request by sending keys. Return a structured
   response through Claude Code's `PermissionRequest` hook (next stage). If
   it cannot be closed atomically, direct the user to operate it manually.
3. Do not pass capabilities or other secrets through `rex run --env`; the
   specification says they are stored with the terminal. Pass only the path
   to a 0600 file for the worker to read.
4. Receive event subscriptions equivalent to `rex events -s <session>
   --json` through the control API (`/api/control`, `rex.control.v1`). Treat
   disconnection as unknown and stop new dispatch until reconciliation is
   complete, applying the existing outbox and unknown rules unchanged.
5. Check the API revision at startup. If it is outside the supported range,
   disable the Rex backend and report an explicit error rather than silently
   degrading.

## Unconfirmed items (to confirm in the spike)

- Exact inputs, outputs, and ID formats for session creation and block
  creation
- Shape of the `program_status` return value (record fields)
- Shape of the `program_status_changed` event payload
- How to close an individual block and which events follow a kill
- Authentication and socket path for direct control API connections
  (`/run/user/$UID/rex/server.sock` is said to be the default)

## Implemented (v0.13.0)

- A persistent Rex session for each worker. Create an anchor shell block on
  first use, then add attempts and sidecars to the same session.
- Split sidecars below the agent block at 30% and run them in the same
  worktree. Starting a sidecar with an existing name returns the existing
  block.
- Record agent and sidecar blocks in Ryugu's `worker_blocks`. Do not expose
  internal handles in snapshots.
- Keep at most the two most recent completed agent blocks and close older
  ones before the next attempt starts. Do not close sidecars automatically.
- Specify both session and block for capture and send. Closing a tab and
  closing the sidecar block itself are separate operations.

## Implemented (v0.14.0)

- OSC 7501 wrapper notifications and subscription to
  `rex events --all --json`. Reconcile program status, blocked notifications,
  child exit, pwd/title, program resume, and client connection count.
- Adopt existing Rex sessions through UI ⇲, CLI `adopt`, or manager `adopt`.
  Record adopted existing blocks as sidecars.
- Reconcile session disappearance and restoration and notify the manager.
  Resolve an unknown attempt automatically only when there is evidence that
  the agent block ended or the program reported done or error.
- Place workers on remote Rex hosts (`rex_hosts` configuration, per-host
  limits, SSH placement of brief and environment files, remote sidecars and
  diffs, and per-host event loops).
- Hand off to another device through UI 📱, CLI `handoff`, or manager
  `handoff`.
- The exact JSON shapes from a real Rex instance and the `program_status`
  method name remain unverified on real hardware. Reconcile by both ID and
  label, and ignore unknown events and fields.

## Implemented (v0.14.1)

- Open Handoff, Sidecars, Diff, Terminal, and Rename directly from the `⋮`
  menu at the right end of a worker row. Show the host name on remote worker
  rows.
- Choose local or a configured remote host in the adopt popover.
