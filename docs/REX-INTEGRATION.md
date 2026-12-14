# Rex integration design notes

For the proposed client architecture and migration, see [Rex client design](REX-CLIENT-ARCHITECTURE.md) and [implementation plan](DAILY-WORKFLOW-PLAN.md). The historical notes below describe earlier assumptions, including label matching and recovery from program status alone.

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

## Implemented: interactive Claude Code workers

Opt in with `ryugu-cli claude-worker --interactive` as the worker command.
The daemon refuses to start with it unless the backend is `rex`. Claude
Code runs without `-p` in the attempt's agent block. This is the first
stage of [the interactive worker plan](REX-INTERACTIVE-WORKERS-PLAN.md):
each request still gets its own block and process, which resumes the
worker's Claude session (`--session-id` first, `--resume` afterwards).
One process is never reused for a second request.

- `claude-worker --interactive` adds `Stop`, `StopFailure` and
  `SessionStart` hooks to the worker's Claude Code settings and passes the
  result as a 0600 file beside the attempt's brief, never as an argument.
  The copy denies the worker reading or editing itself. It refuses to
  start if the settings file cannot be read, because the file carries the
  deny rules.
- `SessionStart` records that the Claude session exists; only then do
  later attempts use `--resume`. On the Rex backend it also marks the
  attempt interactive when the daemon could not tell from the worker
  command.
- The slot is released once, when a `Stop` or `StopFailure` hook arrives
  for an attempt whose task has reported its result and whose spawn has
  been confirmed. The capability dies with the slot, so a late or
  duplicate hook cannot act on a later attempt.
- After the slot is released, the scheduler closes only that agent block
  within about five seconds, unless the worker waits in standby: its
  latest task is done, kept for follow-up (`keep_worker`,
  `ryugu-cli enqueue --keep-worker`) and not archived, and the turn did not
  stop to wait for its own background work. Claude Code then stays at its
  prompt in DETAIL without holding a slot. Ending the standby
  (`ryugu-cli end-standby`), archiving the task (including the automatic
  archive after 24 hours) or enqueueing a follow-up ends the wait, and the
  block is closed on the next sweep. A follow-up still starts a new block
  that resumes the session.
- A standby process counts towards no worker, space or host limit, but
  at most the worker limit of them stay open: when a new standby would
  exceed that, the oldest standby block closes. Each also ends with its
  task's automatic archive. Its attempt's environment file stays until
  then. Archiving the worker's space hides it from WORKERS without
  ending it. The standby indicator clears once the block is closed (by
  hand or by the cap); it still does not promise a live process inside
  an open block, and the follow-up resumes the session either way.
- Typing in a standby terminal (through the block tab or a Rex client)
  runs Claude Code outside Ryugu: its capability is already invalid, so
  permission prompts fall back to the terminal.
- Blocks of failed or cancelled interactive attempts stay open for
  inspection until the worker's next attempt, as before. A block that
  cannot be closed is reported once in the manager chat and left to the
  operator.
- A stop without a report keeps the slot and posts one warning to the
  manager chat, unless the turn ended to wait for its own background work.
  The task stays active until someone reads the terminal, or cancels it.
- If `SessionStart` has not arrived 60 seconds after the claim, the
  manager chat gets one warning: Claude Code is probably waiting on its
  trust or login screen, or its hooks are disabled. Ryugu never answers
  that screen.
- An attempt that reported but still holds its slot 10 minutes later
  (Claude Code interrupted, hooks disabled, daemon unreachable) gets one
  warning. Ryugu does not release it without evidence that the turn ended.
- Closing an interactive agent block by hand ends its attempt like an
  exit, whether Ryugu sees `block_closed` or finds the block gone on
  reconciliation: a reported task stays done, an unreported one fails.
  Reconciliation ignores blocks recorded after it listed Rex's blocks and
  lists it could not parse. An attempt left unknown by a daemon restart is
  resolved by the existing unknown-attempt rules instead.
- Before any attempt of the worker starts, open blocks of its earlier
  interactive attempts are closed; before an interactive attempt, all its
  open agent blocks are. Two processes never hold the same Claude session.

Confirmed on a real Rex and Claude Code 2.1 (isolated session and
workspace):

- The positional prompt is delivered once, also after the trust screen
  is answered. `Stop` fires after each turn with the turn's `prompt_id`.
  `SessionStart` fires only after the trust screen, with `source` set to
  `startup` or `resume`.
- Closing the block ends Claude Code (`SessionEnd` fires) and emits
  `block_closed`, not `child_exited`.
- `--resume` in a new block keeps the earlier conversation.
- The trust screen appears for a new git repository even inside a
  trusted directory. A git worktree of a trusted repository and a plain
  directory inside a trusted one do not show it.
- A missing block or session makes `rex block inspect` exit 3 with
  `not found`; only that counts as already closed.
- Claude Code accepts a `StopFailure` hook in `--settings`.
- Checked 2026-12-14 on a real interactive worker: the Artifact tool
  was not available in that session. No Artifact, ArtifactCheck,
  ArtifactData or ArtifactComments tool was listed, and ToolSearch
  found no matching deferred tool. The session showed no reason, so
  whether authentication, organization policy or settings caused it
  is unknown. Nothing was published. Interactive mode therefore does
  not by itself make Artifacts available in this setup.
- Checked 2026-12-14 on real Rex: about eight seconds from the result
  report appearing as done to the agent block closing, which the
  operator found acceptable. The roughly five-second sweep interval
  needs no change for now.
- Checked 2026-12-14: a kept worker in standby held no slot
  and its block closed on `end-standby`. Its DETAIL
  terminal showed nothing, so typing into the standby terminal and
  where its permission prompts land remain unchecked on real
  hardware. Later CLI captures returned both a trust screen (worker
  stopped there) and, for a standby worker enqueued against an
  existing repository, a prompt-like screen; that standby held no
  slot, and after `end-standby` its worker row disappeared. The
  capture path
  therefore works, and the earlier blank DETAIL terminal is not yet
  explained; typing into the standby terminal remains unchecked.
- Checked 2026-12-14: enqueueing against a brand-new git repository
  started immediately with no trust screen and no warning, because
  the worker runs in a worktree. A later enqueue without a repository
  did stop at Claude Code's trust screen, so the screen can still
  appear for plain workspaces; another such enqueue did not show it.
  Whether the 60-second unstarted warning fires remains unrecorded
  on real hardware; it is covered by unit tests.
