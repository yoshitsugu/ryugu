# Development plan

> Status: development plan (living document). Japanese version: [ja/plan.md](ja/plan.md).

Ordered work queue. Each item lands as its own branch and pull
request, merged after CI passes. Design decisions that gate later
items come first. The ordered queue below is the backbone; the daily
workflow (Today through next-morning handoff) and the interactive
worker plans are merged into this document after it, in that order.

Status markers: ✅ Done, 🚧 Partially done / in progress,
⏳ Planned, ⏸ On hold. A done item stays listed so its decisions,
limits, and acceptance criteria remain findable; its unfinished
stage-2 or follow-up parts are called out separately and are not
covered by the ✅.

## Unfinished at a glance

- Digest failure reasons (queue item 2, stage 2); multiline history
  and `@` path completion (item 1, later stages).
- Digest related-task history, storing resolved references with the
  digest (item 5, stage 2).
- The non-LLM collection diff script, and with it failing a
  collection task on any fetch failure and distinguishing the user's
  own messages from replies outside the collection worker's brief
  (items 6–7). Sending replies from Ryugu (item 7, stage 2, behind
  approval).
- Whether Chief may relay answers to a running worker's
  non-permission questions (item 8, separate decision).
- DB/terminal access for workers (item 9, separate design).
- Event-driven Chief turns (decision B, designed later).
- Daily workflow after the first version: merging multiple issues,
  commit-level approval, per-user checkpoints, direct Rex
  subscription and terminal rendering, live terminal/outcome display,
  explanation improvement, and the comparison experiment.
- Interactive workers: making interactive mode the default (⏸,
  decision of 2026-12-14), standby permission management, Artifact
  availability, same-process reuse (⏸), and the unverified
  real-machine items (empty DETAIL terminal, 60-second not-started
  warning).
- Manager selection of interactive workers: the daemon-side
  `local_interactive` validation and the remaining selection rules
  and verification below.

## 0. Independent PR review gate — ✅ Done, limits remain

A worker can hide a modified tracked file from the local diff review
with `git update-index --assume-unchanged` or `--skip-worktree`.
The main countermeasure is an independent, read-only review worker
after a PR is opened, comparing the GitHub PR diff (a source of
truth independent of the worktree) against the task intent, as a
pre-merge gate. PR content is data, not instructions. As a cheap
auxiliary, the daemon flags assume-unchanged / skip-worktree paths
in the diff view as a warning only; flags are never cleared
automatically. Limits: uncommitted hidden changes never reach the
PR (so they cannot be merged either), reviews by the same model
family can share blind spots, and each PR costs one review run.
See [application structure](application-structure.md) for the gate
as built. The source plan marked this item "in progress"; the
initial gate and the daemon-side trigger have since landed, so it
is marked done here with the limits above still in force.

## Design decisions first

### A. TODO data model — ✅ Done

Extend the INBOX TODO payload instead of adding a table: `body`
(Markdown, 16 KiB cap), `priority` (A/B/C), `state`
(`todo`/`waiting`; done and canceled reuse `answered`: done keeps
the existing `{"done":true}` answer, canceled is
`{"outcome":"canceled"}`), `links` (display URLs), `external_ids`
(normalized dedupe IDs, kept separate from display URLs), and
`task_ids`. Updates use revision-checked optimistic locking.
Reopen returns `answered` to `open`, clears `remind_at`, keeps
decision history, and is rejected when an open TODO already carries
the same external ID. Done/canceled TODOs stay findable by external
ID so collection does not resurrect them. The snapshot carries the
full payload for now; trim only if size or rendering demands it.
Personal TODOs live in a dedicated space; cross-space handoff is
manual until it hurts often enough.

### B. When Chief runs — decision in force, event-driven turns ⏳

Chief does not start autonomously at first. Collection workers
return structured update candidates that the daemon validates and
applies. Chief writes TODOs only in user conversation turns.
Event-driven Chief turns are designed later, with dedupe,
recursion, and rate limits as their own problem.

## Order

1. **Multiline Chief input, stage 1 — ✅ Done** (small): shared
   multiline widget (TextView in a scrolled window, 1–8 lines,
   Enter sends, Shift+Enter / Ctrl+J newline, IME composition Enter
   does not send) for the Chief chat and Today free answers. Keep
   drafts on send failure. Cap total input bytes in the daemon so
   long pastes cannot exceed OS argument limits. History and `@`
   path completion are later stages (⏳); `/` commands are out of
   scope.
2. **Digest-pending display — ✅ Done** (small): daemon tracks
   attempts being summarized in memory; snapshot results carry
   `digest_pending`. GUI shows "summarizing" with the raw output
   dimmed, not folded, and swaps in the digest without losing
   scroll position. Counts and notifications unchanged. Failure
   reasons are stage 2 (⏳).
3. **TODO model (A), then GUI detail — ✅ Done**: Today detail pane
   with Markdown preview (pulldown-cmark to Pango markup; headings,
   lists, display-only checkboxes, links, code, emphasis; raw HTML
   and unsupported syntax shown verbatim; escape everything;
   http(s) links only) and TextView editing with draft protection
   against polling redraws and revision conflicts. "Today" scope
   uses the existing snooze (`remind_at`) for now.
4. **Chief TODO operations — ✅ Done**: Chief input includes the
   space's TODOs (open, plus done/canceled in the last 24 hours)
   with id, revision, title, priority, state, body head and size,
   task_ids. One `todo_op` action (create / update / append_body /
   done / reopen / cancel / snooze via the existing remind). No
   full-body replacement from Chief, only appends. Stale revisions
   are rejected and surfaced, never retried automatically.
   `enqueue` gains an optional `todo_id`. Chief edits TODOs only
   when asked and proposes completion instead of marking done
   itself. Changes are recorded in `events` with actor, revisions,
   changed fields and previous values; no undo operation.
5. **Digest link extraction, stage 1 — ✅ Done**: extract link
   candidates from all fields of the current report (not just the
   summary), covering GitHub issues, Jira (configured base URL),
   and Slack permalinks. Only the current report is a source, so a
   digest still cannot invent URLs. Related-task history is stage 2
   (⏳) and only then are resolved references stored with the
   digest.
6. **Autonomous secretary split — 🚧 Partially done**: diff
   detection (new items, state changes) is a non-LLM script;
   wording (TODO detail, priority) is a worker only when something
   meaningful changed; storage, priority, and notification pacing
   stay in Ryugu. Workers submit update candidates; only tasks from
   the configured collection schedule may update existing TODOs, and
   only by adding links and appending body. Collection completion
   does not notify; additions and reopen candidates notify once.
   One schedule; any fetch failure fails the task so "nothing new"
   and "fetch failed" stay distinguishable. TODO.org migration
   feeds the same intake read-only and is reconciled before any
   switch-over; originals are kept.
   As built: the intake, the collection mark on a schedule, reopen
   candidates and the notification pacing exist. The non-LLM diff
   script does not (⏳): the collection worker reads the sources
   itself, and a run that could not read one reports it as an open
   issue, which keeps the result visible, instead of failing the
   task.
7. **Waiting on replies — 🚧 Partially done**: TODO
   `state = waiting` with the target external ID and `last_seen`;
   detection rides on the diff script; a new reply from someone
   else flips it back to `todo` and appends a summary via the
   candidate intake. Returning to work is manual (standby
   continuation or a new brief built from the TODO). Sending from
   Ryugu is stage 2 (⏳), behind approval.
   As built: `waiting_on` and the reply candidate exist; telling
   the user's own messages from a reply is left to the collection
   worker's brief until the diff script exists.
8. **Worker terminal input unification — ✅ Done** (small):
   focusing the terminal view accepts typing, paste, and existing
   keys directly. Whether Chief may relay answers to a running
   worker's non-permission questions is a separate decision (⏳).
   VTE only if these prove insufficient, after checking what Rex
   can stream.
9. **DB/terminal access for workers — ⏳ Planned** (separate
   design): first a limited DB path (read-only MCP server or scoped
   script via worker profiles; user-held tunnel plus read-only
   credentials when only the user's terminal has a route). Generic
   terminal lending only when a real case demands it, documented as
   protection against mistakes by a trusted worker, not a
   permission boundary.

Items 1 and 2 are independent and can land in either order. Items
3–4 depend on A; 6–7 depend on A and 4.

## Daily workflow: from Today to next-morning handoff

The first version is implemented and tryable (below). Open the
[screen demo](ryugu-today.html) in a browser and pick a scene at
the bottom; see also [philosophy](philosophy.md) for the design
background and evaluation method. The canonical design is
[application structure](application-structure.md). The demo's
instant resume, fixed durations, and mock review do not guarantee
product behaviour.

### The experience to deliver first

In the morning, opening Ryugu shows what needs the user's
judgment, what is the user's own manual work, and what was left to
workers. Selecting a question shows what is to be decided, why
now, and what stalls if it is deferred. An answer remains visible
on the next screen. A deferred item returns at the promised time.

**In the first version, one judgment runs through multiple tasks,
outcome review, and the next morning.** The manager (Chief) doubles
as secretary. Starting the app, switching screens, time updates,
and expanding saved explanations never call an AI. Normally Today
alone suffices; when there is an exception, the user can move to
the relevant task, terminal, or evidence.

| Screen | What it tells you | Evidence used |
| --- | --- | --- |
| Today | What to decide first, what can wait | Open questions, permissions, tasks needing recovery, TODOs, deadlines, reminder times |
| Work status | Whether an answer arrived, where things are stuck | Answer records, receipt/progress of the target attempt, execution slots, Rex state |
| Review | What to check, and how far | Chosen specification, target version, actual diff, test results, the user's check records |
| Handoff | What changed since last time, and what remains | Last confirmed position, decision and change history, current open items |

### What the first version lets you try — ✅ Done

Press "Today" at the top left of the GTK window; press it again to
return to the conventional operations screen. Merely opening the
screen never queries the manager. To operate it, update app,
daemon, and CLI together.

1. **Today**: compare the manager's proposed specifications. One
   selection registers the displayed new tasks together. Before the
   decision, no task or worker is created. "Withdraw" ends without
   registering. Ordinary questions also accept a free answer. For a
   permission check, read the operation and its target and allow or
   deny one at a time. "+ TODO" adds manual work that uses no
   worker.
2. **Work status**: see the state after registration. For an
   ordinary question, distinguish answer saved, received by the
   CLI, progress after receipt, and completion report. A 30-minute
   deferral changes notifications and counts. A worker waiting for
   an answer keeps using an execution slot; standby after task
   completion uses none.
3. **Review**: compare the chosen specification, the expected
   result, the last ordinary question answered during this run, and
   the completion report. Up to 100 items, unchecked first. The
   evaluation of a completion report and the check of a diff are
   recorded separately. For the latest completed task, after its
   execution slot is released, the Git diff shown in the diff tab
   can be marked checked. On save, the execution generation, task
   version, and diff fingerprint are re-verified. If the content
   changed when the diff is reopened or reloaded, a re-check is
   prompted. An empty diff and a diff truncated at the display
   limit cannot be recorded. This does not approve the whole work
   tree or a commit. No re-run, merge, or publication is performed.
4. **Handoff**: see the 30 most recent answers and the changes.
   Changes are the latest 50 the first time, then 50 at a time from
   the confirmed position. The confirmed position is shared per
   space. Reports needing fixes and unchecked reports are shown
   separately and remain even after changes are marked confirmed.
   From a needs-fix report, a draft can be created to consult the
   manager on a fix policy.

#### Advancing multiple tasks with the same answer — ✅ Done

1. In Today, open a question awaiting an answer and enter a free
   answer.
2. Open "Send the same answer to other tasks", check the task
   names, questions, and impact, and tick only the questions that
   can proceed with the same answer.
3. Press "Answer these N questions including this one". Choices
   and "Answer this question" apply only to the one open item.
4. After saving, confirm receipt, resume, and completion per task.
   In Handoff, batch answers included in the recent answers are
   shown grouped together.

2–8 ordinary questions in the same space can be selected.
Deferred items, permission checks, and questions from reception
are excluded. If even one target's version or execution changed
before sending, nothing is saved and a re-check is prompted.
Progress after receipt differs per worker.

#### What Today prioritizes — ✅ Done

Settings can enable "Open Today at startup". Alt+1–4 moves between
screens; the initial display is three columns (navigation, list,
detail). Alt+M opens the chat on the right; on a narrow screen the
chat overlays. "Ask the manager" only creates a draft containing
the selected question and never overwrites an existing draft.

Answer requests are ordered: permission checks, questions confirmed
to be awaiting an answer in the current execution, issues whose
decision enables registering many new tasks, then other questions.
Ties go to the older request first. Manual work and deferred items
are grouped separately. Task state is judged from daemon data.
List updates never switch the selection on their own.

The manager's `decision.plan` and an ordinary question's `payload`
can carry an optional `explanation`. Workers specify it with
`ask-human --kind question --explanation-json`. Each field is plain
text of at most 500 characters; before/after are specified
together. Older cards remain readable with just the existing five
fields. Permission checks do not accept this extension.

```json
{
  "why_now": "This decision determines the output and test specification.",
  "example": "If 3 of 100 people have withdrawn, the proposal outputs 97.",
  "before": "Output everyone",
  "after": "Output only current members",
  "agreement": "Previously we decided the screen list shows only current members."
}
```

#### Comparing the display after an operation — ✅ Done

Each choice in a manager proposal or ordinary question can carry
an optional `preview`. The last step is shown first, and numbered
steps go back to earlier ones. For example, this choice shows the
count displayed when returning from detail:

```json
{
  "label": "Keep the filter",
  "expected": "Only the 2 unshipped items are listed",
  "recommended": true,
  "preview": [
    {"action": "Open order 108", "rows": [["Status", "Unshipped"]]},
    {"action": "Return to list", "rows": [["Filter", "Unshipped"], ["Shown", "2"]]}
  ]
}
```

1–4 steps, each with 1–5 label/value pairs; each string is 1–96
characters with no newline. Use fictitious data in examples. Only
when a worker actually verified the result may it pass an array in
the same format to `report-result --preview-json`. Review places
the proposal's expected result beside the worker's report. The
display example is built from saved text; operating it never
launches the real app or auto-approves a report.

Work status compares the most recent execution times of tasks that
started from the same decision, showing elapsed time including
answer-waiting, with the longest task as the bar's basis. Progress
rates and completion estimates are never guessed.

#### Checking during development

- For manager output examples, see `decision` in
  [chief.md](../crates/ryugu-core/skills/ryugu-chief/chief.md):
  a single issue with 2–4 proposals and 1–8 independent new tasks
  using the same host and repository. For ordinary-question
  comparison proposals, pass an array in the same format with
  `ask-human --kind question --choices-json`. At most one proposal
  may carry `"recommended": true`; with none, all are shown at
  equal strength.
- To try it directly via operator RPC, pass `space`, a unique
  `operation_id`, and `plan` to `propose_plan`. Specifying
  `workflow: true` in `snapshot` includes answers, reviews, and
  changes. `decide_plan` takes the displayed `request_id`,
  `expected_revision`, and a 0-based `choice` or `dismiss: true`.
  Resending the same version and choice returns the first
  registration result.
- If `snapshot.batch_answers_supported` is true, the operator
  `answer_questions` is available: pass `space`, `text` (at most
  4000 characters), and a `targets` array with each question's
  `request_id`, `attempt_id`, and `expected_revision`. Answer
  history is tied together by `group_id`.
- Merging multiple issues, commit-level approval, and per-user
  confirmed positions are later work (⏳). Rex is reconciled via
  the CLI; direct subscription and terminal rendering are not yet
  migrated (⏳).

### What the implementation at the start showed

These findings constrain the design and are kept as recorded:

- The INBOX returned by `snapshot` in
  `crates/ryugu-daemon/src/store.rs` contains open items only.
  `answer_inbox` checks the revision and records the answer and
  `decisions` in one transaction. It sets `agent_state` to busy
  immediately after, so that value alone cannot prove a resume.
- A question in `inbox_items` points directly at one attempt. The
  existing dedupe prevents duplicate creation; it cannot ground
  distributing the same answer to different workers.
- `ask-human --wait` in `crates/ryugu-cli/src/main.rs` repeats
  `wait_answer`. Returning a new exit state for deferral would cut
  the wait, so a deferred item stays open.
- The counts in `crates/ryugu-app/src/attention.rs`, the daemon's
  per-space aggregation, and GUI notifications are linked. Hiding a
  display alone must not treat an unanswered item as resolved. The
  read state of existing results is also independent of review
  pass/fail.
- `run_reception_inner` in `crates/ryugu-daemon/src/main.rs` builds
  the ordinary manager input. The latest explanation is not always
  already generated; a new question is shown immediately in the
  worker's own original text.

### What design review changed

| Initial proposal | Adopted proposal | Reason |
| --- | --- | --- |
| Answer INBOX items together afterwards | From before startup, multiple tasks reference one issue | Reduces duplicated judgments and wasted startups |
| Record the judgment per task | Separate one decision from individual delivery/receipt | No need to answer again if some tasks do not resume |
| Guess current state on each screen | The daemon builds shared display data | Prevents counts and resume displays from disagreeing |
| Fix to the session of residence | Track by connection target and full block ID, resolve the move destination | Can coexist with another Rex client |
| First version up to answer and deferral | Through simple review and handoff, one full day | Lets the first version evaluate reduced re-asking |

### Implementation order

PRs 1 and 2 can proceed in parallel; PR 3 joins them. PRs 4 and 5
use the same display contract, and PR 6 runs one full day through.
Each PR is a guide for a review unit. The first version built on
this sequence is tryable as described above; items the sequence
explicitly deferred remain ⏳.

#### PR 1: Make the judgment an independent unit — ✅ Done (first version)

- Put issue, version, dependency, and decision types and
  transitions in `ryugu-core`. Let the manager's ordinary response
  specify purpose, settled matters, and unsettled issues, with the
  daemon validating where they apply. A task awaiting judgment is
  not claimed until its dependencies resolve; standby registration
  is possible from a running task too.
- Add issues, dependencies, decisions, and delivery schedules to
  `store.rs`. Treat an existing ordinary question as a standalone
  issue and keep old `decisions` as a compatibility audit record
  only. Never regroup history by guesswork. Separate permissions
  and TODOs from this path.
- In the operator decision command, validate the presented
  version, every target's ownership and state, and the operation
  ID. Put a uniqueness constraint on the issue version and finalize
  the decision and each delivery schedule atomically. Return to
  `wait_answer` a compatibility response for just the relevant
  dependency. A pre-startup dependency goes to the ordinary queue
  only once all conditions are met.
- Unorganized questions remain even if the manager stops. Do not
  enable shared-judgment creation until multiple-target presentation
  and decision are supported.

**Acceptance criteria**: Store tests verify double answers to the
same issue, target changes, a different space, multiple unsettled
dependencies, misapplication by an old client, and a crash after
finalization. Past permissions/decisions are not reused when a
target is added.

#### PR 2: Separate Rex observation from execution instructions — 🚧 Partially done

- Put per-host connections, typed events and listings, and feature
  detection in `rex-adapter`. Gradually separate execution,
  observation, and terminal operations from the current
  `WorkerBackend`. Let process and fake participate in the same
  task model without implementing terminal features.
- Move `ryugu-daemon/src/rex_events.rs` and `rex_event_loop` to
  processing with per-host sync state; see
  [application structure](application-structure.md) for the
  connection design. Carry host information from event reception
  through to the Store. Remove label-match-only auto-linking and
  finalization from old program state alone via
  `auto_resolve_unknown_from_rex`.
- Verify with an isolated real Rex: subscription start, events
  arriving before the initial response, resync, multiple clients,
  move/restore, and a lost response to the same operation. Until a
  direct connection can be verified, use CLI read results and
  reconciliation, and make unfinalizable states explicit. Never
  start from both the CLI and a direct connection.

**Acceptance criteria**: Fixtures cover same-name sessions, a
different host, detached, move, parent idle / child blocked,
disconnect, and a different process after restore. If
indistinguishable, prevent erroneous termination, resubmission, and
permission inheritance. Never steal another terminal's display.

The direct-connection parts of this PR are the ⏳ remainder: direct
subscription and terminal rendering are not yet migrated, and Rex
is reconciled via the CLI (see "Checking during development").

#### PR 3: Separate tasks that received an answer from tasks that resumed — ✅ Done (first version)

- After `ryugu-cli` reads an ordinary question's answer, record
  receipt specifying request and attempt. The daemon verifies the
  issuer, execution generation, and permission. Duplicate receipt
  is harmless, and an answer is never re-executed because a
  notification failed.
- "Accepted" is the DB answer finalization, "received" is the CLI
  receipt notification, and "resumed" is judged by the target
  task's explicit progress or result after that. If the result
  arrives first, go straight to completion. For an old worker with
  no evidence, keep "resume unconfirmed".
- In work status, tie the answer to the latest execution record
  and show assignee, items to confirm, last update, execution slot,
  and failure or cancellation. Finished work moves to history and
  is not added to the running-worker count. Distinguish execution
  time from answer-waiting. Do not use the demo's fixed durations;
  with no basis for prediction, show elapsed time only.

**Acceptance criteria**: A worker that disconnects or ends right
after an answer is not misdisplayed as "resumed". A new attempt
cannot receive an old answer.

#### PR 4: Today, and moving from exceptions — ✅ Done (first version)

- Add `today.rs` and pure display functions to `ryugu-app`. Input
  is per-space display data the daemon assembled at one point in
  time, plus connection state. Time-injected judgment is
  concentrated on the daemon side.
- Keep the existing space switching, manager chat, queue, DETAIL,
  terminal, diff, and settings. Add Today via GTK page switching,
  with an immediate way back to the conventional screen. At small
  widths, go back and forth between list and detail; on return,
  restore selection and scroll position.
- `permission` gets a dedicated field where the operation and
  target can be confirmed in the original text; `question` and
  `reception_question` are judgments; `todo` is manual work.
  `needs_attention` with no corresponding question and startup-wait
  warnings go to the recovery field. Never display "no reply
  needed" while a permission or fault exists.
- Count an issue as one item and show the tasks depending on it
  underneath. Only with an old daemon is one question treated as
  one item. Deduplicate corresponding tasks by task ID. If there is
  merely a question, label it "related task"; only a task actually
  confirmed waiting is "stopped".
- Order items with a certain deadline by time; ties are stabilized
  by existing priority and creation order. Attach no baseless
  deadline. Never change the selection during operation. While
  disconnected or in first sync, state the freshness explicitly and
  stop change operations.
- Inherit dimensions, fonts, line height, and theme from the UI
  rules in [philosophy](philosophy.md). Sea blue is for selection and
  recommendation, orange for time-related attention. Show state in
  text as well. Separate adopting the new SVG logo and updating
  distribution icons from functional changes.

**Acceptance criteria**: Connected to the existing daemon,
ordinary questions, permissions, manual work, and faults can be
distinguished. The same TODO is not double-counted as a review
plan. Viewing a screen does not unintentionally increase manager
turns or read events.

##### Showing the information a judgment needs, and a copy of the answer

- Define optional data for ordinary questions in
  `ryugu-core/src/domain.rs`, keeping the existing required five
  fields. Align `ask-human` in `ryugu-cli`, the worker
  instructions, [chief.md](../crates/ryugu-core/skills/ryugu-chief/chief.md),
  and the daemon's `ask_human_in`.
- Accept a choice's stable key, display name, what happens when
  chosen, recommended key, impact of deferring, previous agreement,
  evidence references, and an optional deadline. Validate array
  length, character counts, key duplication, and reference targets.
  Draw comparisons only in permitted formats such as GTK text and
  tables; never execute arbitrary HTML or commands.
- When information is missing, fall back to the existing question
  and free answer. Never make a UI where only the recommended
  proposal can be chosen. Put an answer button directly under each
  comparison column and keep the free answer. "Ask the manager"
  opens a draft with the question attached and passes it to the
  existing chat only when the user sends it.
- Fix the `answer_selected` destination to the issue ID/version and
  target version at render time (the old path only: request ID and
  revision). Keep the answer format readable by the existing CLI.
  Prevent double presses while sending and do not carry a click
  over to the next question. On success, show the selection and
  "accepted". On timeout, reconcile via a decision lookup by
  operation ID (old path: `inbox_answer_status`) and re-fetch;
  never resend automatically.
- Fetch answered copies limited to within the space. Keep the
  question text and selection versions; never rewrite a past
  decision with a new manager interpretation. Do not copy raw
  permission-request data into the ordinary judgment history.

**Acceptance criteria**: New and old questions mixed together can
still be answered. Simultaneous answers from another terminal
succeed only once. Moving between screens never mis-answers a
different question. Answers can be confirmed after reconnecting.

#### PR 5: Make deferral, re-notification, and counts consistent — ✅ Done (first version)

- Add a re-notification record tied to the issue and the user.
  Persist the re-notification time in UTC and display local time
  and date on screen. Set/change/clear it with the operator-only
  `set_reminder`, validating ownership, unsettled state, kind,
  target version, and notification generation, and updating the
  notification generation and events. A notification alone does
  not change the issue version.
- Targets are ordinary questions only; permission requests, faults,
  and TODO completion take separate paths. The initial version is
  limited to time specification and does not release the execution
  slot. If held, say so before deferring. Never offer a candidate
  beyond a known deadline. Reflect answers, cancellation, and
  expiry while deferred.
- `unanswered = items decidable now + awaiting re-notification`.
  Separate this breakdown from permissions, recovery, and manual
  work. Keep the existing `needs_you` for compatibility and compute
  the new-screen counts in the daemon from the same conditions; the
  new GUI uses the same value for the space badge, title, and list.
  If unanswered items remain, show the deferred count and next
  time.
- The daemon's periodic processing records arrival exactly once
  and picks up overdue items on restart too. In `attention.rs` and
  `notify_changes`, distinguish re-notifications of the same issue
  by generation and do not ring again on multiple screen updates.
  While the GUI is closed, leave it in the daemon and return it to
  the list on next connection. Never claim an OS notification
  arrives from a closed GUI.

**Acceptance criteria**: Deferring one and answering the other
leaves one remaining item. After restart/reconnection it returns
exactly once. If answered on another terminal while deferred, it
does not return. Additional AI calls: zero.

#### PR 6: Hand what was decided to review and the next day — ✅ Done (first version)

1. **Review**: tie together the decision, task, attempt, artifact
   version, check procedure, expected result, evidence, and check
   state. Use the existing TODO as the plan's reference source and
   never create the same plan twice. First, open the existing diff
   tab and test results; do not embed the demo's order app. Open an
   operable preview only when an existing sidecar or similar is
   available. No auto-start or external publication.
2. **Recording checks**: the user explicitly marks "checked" or
   "needs fix". As with `comment_worker`, verify the target version
   such as attempt and diff fingerprint; on change, indicate a
   re-check is needed. Read state, test success, review completion,
   merge, and publication are independent facts. Additional work
   uses the existing continuation request.
3. **Handoff**: synthesize new decisions, changes, and failures and
   the current open items from the confirmed position of the space
   and user. The first time, limit to recent history. Past
   deferrals remain even outside the period, and archived requests
   stay referenceable from decisions. Never advance the confirmed
   position merely by opening a screen while unchecked.

**First-version acceptance scenario**: Prepare two tasks waiting on
the same issue and one task waiting on a different issue. Defer the
latter and answer the former once. One resumes; the other is
unconfirmed due to a Rex disconnect. Even after reconnecting, the
same work is not started twice. The next morning, show the issue
whose re-notification arrived and the unchecked outcome separately.
Confirm that even as the number of tasks grows, answering a shared
judgment takes only one answer.

**Acceptance criteria**: The expected result changes between A and
B. If the actual result is the opposite, it remains a check target.
The next morning, unanswered, unchecked, and needs-fix can be
distinguished and traced back to the original material.

#### Extensions after the first version — ⏳ Planned

- **Terminal and outcome display**: from environments where a
  direct connection is verified, live-display only the selected
  block. Introduce sidecar operation previews and detached startup
  in stages as separate features.
- **Explanation improvement**: first save only explicitly stated
  preferences per space, revocably. Then, in an ordinary manager
  response, optionally offer one display-improvement proposal for
  re-asking. Try it time-limited and format-limited, and revert if
  ineffective. Never learn permissions or target scope. Do not
  re-save full conversation text or run periodic inference just for
  reflection.

### Compatibility, verification, and rollout

- Detect new features via optional snapshot items and the list of
  available operations. With an old daemon, limit to existing
  operations; with a new daemon, keep the old CLI's individual
  answers to standalone questions. Reject a shared judgment from an
  old client that cannot present multiple targets and direct it to
  a supporting client. State the constraint that a deferred
  question is displayed in the old GUI. Also check the
  `ryugu-client` protocol inspection and remote-path regressions.
- SQLite uses additive migrations; verify migration and restart on
  a copy of an old DB. Including space moves/deletes, retries, and
  archiving, never mix in another space's or connection target's
  history. Disabling the new UI keeps answers and history. An old
  daemon cannot interpret dependency conditions: never save an
  unsettled task as queued, claimable by the old version. Rollback
  stops at disabling the new UI first. Before returning to an old
  daemon, stop delivery and reconcile running, undelivered,
  shared-judgment, and re-notification items; if unresolved
  dependencies cannot be evacuated into a form the old version also
  cannot start, do not roll back.
- The Store is tested with injected time; the GUI with combinations
  of saved snapshots and Xvfb. Scenarios for the new screens run in
  the same isolated environment as `scripts/ui-e2e.sh`. Check
  ordinary process, interactive Rex, remote, and disconnected
  behaviour.
- Following CI, run `cargo fmt --all --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`, and `cargo build --workspace`. Add
  `scripts/e2e.sh`, `scripts/fault-e2e.sh`,
  `scripts/rex-interactive-e2e.sh`, and
  `scripts/remote-profile-e2e.sh` as appropriate.
- Check light/dark, narrow width, enlarged fonts, and keyboard-only
  use for confusing targets and choices. First make it switchable
  with the conventional UI and run the comparison experiment in
  [philosophy](philosophy.md). 1/5,000 is a long-term goal. Compare
  time to a correct judgment, interruptions, re-asking, oversights,
  rework, AI call count, and total token volume. A proposal that
  shortens time but increases misjudgments or oversights is not
  made the default.

## Interactive Claude Code workers on Rex

### Goals

- Local Claude Code workers start interactively in a Rex terminal,
  with approvals and result reports aggregated in Ryugu. The
  terminal during work is viewable from DETAIL.
- The manager keeps the current `claude -p` and JSON Lines
  contract. Codex, custom commands, remote execution, and the
  existing process method keep compatibility.
- Under [Claude Code's Artifact availability
  conditions](https://code.claude.com/docs/en/artifacts#availability),
  Artifacts are disabled by default under `-p`. Even after an
  interactive start, check authentication, organization policy, and
  settings. If publication is impossible, keep the HTML and convey
  the reason and where it is saved. Never automatically send to
  another service or widen the publication scope.

### 1. Confirm startup and ending conditions on real hardware — ✅ Done (stages 1–2)

Use the existing Rex backend (see
[application structure](application-structure.md)) and an isolated
test state directory. In a dedicated Rex session, start `claude`
without `-p` with the workspace as cwd. Try a session ID the first
time and `--resume` with a confirmed ID when resuming.

- Deliver the CLI's initial instructions exactly once. At a trust
  confirmation or login screen, stop and tell the user; never agree
  automatically.
- Check for the Artifact tool with dummy HTML. A publication trial
  is limited to dedicated test data with explicit permission. In
  the real-machine check of 2026-12-14, the interactive worker
  session had no Artifact tool and no reason was displayed:
  interactive startup alone does not make Artifacts usable.
- Verify how to tell that Claude became input-ready after a result
  report, recording the Stop hook, Rex events, and the real
  process's exit. Never judge by screen wording or a fixed period
  of no output alone.
- If the next request cannot be safely distinguished in the same
  process, introduce first the method of ending the block per
  request and resuming the same workspace and Claude session.

The real-machine results and stage 1 are summarized in
[application structure](application-structure.md): stage 1 starts a
block per request and resumes the Claude session, with no
same-process reuse. Stage 2 (with `keep_worker`, leaving the
process during standby without using a slot; ending standby and
closing the block at the 24-hour auto-archive) is in the same
place. Unverified on real hardware (⏳): the cause of the empty
DETAIL terminal case, and the 60-second not-started warning. A
doctor PASS confirms configuration preconditions only; it does not
guarantee that an interactive session starts normally or that the
approval path is healthy.

### 2. Separate session and execution slot — ✅ Done (stages 1–2)

Previously `report-result` completed the task and the process exit
filled `attempts.slot_released_at`. In interactive mode the process
remains, so separate these units:

| Unit | Information held |
| --- | --- |
| worker | Host, workspace, Rex session and block, Claude session ID |
| attempt | Task, execution generation, permission, result report, stop confirmation, execution slot |

- In `crates/ryugu-daemon/src/store.rs`, release the slot exactly
  once when the stop confirmation of the same execution generation
  as the result report is present, handling reversed-order and
  duplicate events. Never send the next instruction on a report
  alone.
- Waiting for an INBOX answer keeps the execution slot. A stop
  without a report is not treated as success; check the situation.
  While unknown due to a communication break, keep the slot.
- With `keep_worker` enabled, standby consumes no slot, and the
  next request secures a slot anew. On normal ending and
  `end_standby`, close only the target agent block; sidecars and
  work files remain.
- Keep a standby process from leaving management at the 24-hour
  auto-archive. Reconcile the WORKERS running count, standby
  display, and the various limits.

### 3. Update instructions and permissions per execution — 🚧 Partially done

- Add an interactive startup path to `crates/ryugu-cli`, keeping
  the existing brief, PermissionRequest hook, `ask-human`,
  `report-result`, and TODO addition.
- Current environment variables are fixed to the attempt at process
  startup. Before reusing the same process, provide a mechanism for
  the CLI and hooks to verify the execution generation per request;
  never give an old call new permission. If indistinguishable, do
  not reuse the process. (Same-process reuse is ⏸; see the decision
  below.)
- `crates/rex-adapter` specifies both session and block. Secrets
  never go in arguments, terminal input, or logs; pass them via a
  permission-restricted file. Never use key sending for approval.
- Deliver continuation requests serially to the existing worker.
  If delivery is unknown, reconcile instead of resending. On
  cancellation, daemon restart, or Rex disconnect, never release a
  different execution slot with an old ending notification.

### 4. Verification and migration — 🚧 Partially done, standardization ⏸

1. Store unit tests confirm double reports, delayed events,
   permission expiry, resume from standby, and starting another
   task at a limit of 1.
2. With a mock Rex and mock Claude, verify initial instructions,
   additional instructions, allow/deny, result report, restart,
   cancellation, and sidecar retention. Pass the conventional
   process and remote regression tests too.
3. Provide a stage where interactive mode can be explicitly chosen
   on real hardware. Before startup, diagnose whether Rex and
   Claude are usable. On failure, never automatically run the same
   request by another method.
4. After real-machine verification, make Rex interactive mode the
   standard for new local Claude workers, respecting existing
   explicit settings. At migration, pause new delivery temporarily
   and switch only once no running requests or pending approvals
   remain. (⏸ Held by the decision below.)
5. For rollback, record the standby sessions' state, stop new
   delivery, then restore the previous backend and worker command.
   Never resubmit a processed request.

### 5. Decision (2026-12-14): interactive mode stays opt-in

After the real-machine check and review, standardization in
section 4 is held; interactive mode remains an explicit choice
(opt-in) and print mode is the default.

Grounds:

- Even an interactive worker could not use the Artifact tool, and
  no reason was displayed. The main motive for standardization
  disappeared. Artifact availability and stable worker operation
  are independent problems; even if Artifacts become usable, that
  alone does not standardize interactive mode.
- Direct input to a standby terminal is outside Ryugu's
  management. The permission of an attempt whose execution slot was
  released is invalidated, and permission confirmation returns to
  the terminal side. Requesting additional work from a standby
  terminal can proceed outside approval management and concurrency
  management. Making direct input an official feature requires
  either stating explicitly that it is unmanaged, or a mechanism to
  re-acquire an execution slot and permission as an additional
  request.
- Terminal visibility itself has value: investigating why work is
  stuck, real-time confirmation, identifying the cause when a
  problem occurs, and possibly differentiating Ryugu as an
  orchestrator using Rex. Acknowledging that value, operational
  risk was judged to outweigh it at this point.
- The cause of the empty DETAIL terminal case and the real-machine
  check of the 60-second not-started warning are unfinished (⏳).
  A doctor PASS confirms configuration preconditions only and does
  not guarantee normal interactive-session startup or approval-path
  health.

Next investment order:

1. Let the manager choose the execution method per task (next
   section). The default stays print; choose an interactive worker
   only for work the user may intervene in midway or wants to
   follow in the terminal. Use the existing named-command selection
   via `worker_cmds`. Never switch automatically based on whether a
   repository exists.
2. Clarify permission management during standby (⏳).
3. Continue investigating Artifact availability independently
   (⏳).
4. Same-process reuse is held (⏸). Conversation continuation via
   `--resume` achieves the main purpose, and reuse complicates
   per-execution-generation permission separation. Its priority may
   stay low until startup time is an actual problem.

Conditions for reconsidering standardization: not only convenience
(sufficient value in Artifacts or terminal operation), but also
startup (detecting and recovering from trust-confirmation or
login waits), approval (permissions and approval paths during work
and during standby, respectively), execution slots (verified on
normal ending, abnormal ending, and cancellation), and terminal
(stable confirmation from DETAIL) must all be in place.

## Manager selection of interactive workers — 🚧 Partially done

The implementation plan following the decision above. Its target
is local Rex Claude Code tasks submitted from the manager chat:
ordinary requests run with the current settings, and only requests
the user wants to follow in the terminal can choose the interactive
method. As built, the daemon passes the manager each named worker
command with an interactive flag and whether the default is
interactive, and the manager's rules choose an interactive command
per task only when the user will intervene or follow the terminal.
The daemon-side validation and remaining rules below are the ⏳
remainder; where the as-built shape differs from this plan
(`local_worker_default` / `local_interactive_workers` /
`local_interactive`), the plan text is kept as the recorded design.

### Usage image

When running ordinary local Claude in print mode, register one
named interactive command in the existing daemon settings. The
relevant excerpt follows; the name is arbitrary. (See
[running Ryugu](running.md) for configuration.)

```json
{
  "worker_cmd": ["ryugu-cli", "claude-worker"],
  "worker_cmds": {
    "claude-live": ["ryugu-cli", "claude-worker", "--interactive"]
  }
}
```

Rex is a prerequisite: with the process backend, registering an
interactive command itself is rejected at startup validation.
Settings are never rewritten automatically.

| User request | Manager behaviour |
| --- | --- |
| "Investigate the test failure" | Omit `worker_cmd`; normally print |
| "Investigate the test failure; I want to follow it in the terminal" | With the example above, attach `worker_cmd: "claude-live"` and say it will proceed interactively |
| "Stand by when done" | Specify only `keep_worker`; standby need and execution method are independent |
| "Make an Artifact" / "Tell me the progress" | That alone does not choose interactive; Artifact availability is not guaranteed either |
| "Do the next fix with the same worker" | Submit as a continuation of the existing worker; a one-time interactive specification is not inherited |
| "Keep fixing it while I watch the terminal" | Specify the interactive command again on the continuation to the same worker |

Never branch on whether a repository exists. A continuation
request acquires an execution slot and permission as a new
attempt. Never guide direct input to a standby terminal as a means
of additional work.

### Implementation steps

#### 1. Pass the information selection needs from the daemon

The manager input in `crates/ryugu-daemon/src/main.rs` currently
has only the list of `worker_cmds` names. Keep the existing list
and add:

- `local_worker_default`: the local default's provider and
  interactive determination.
- `local_interactive_workers`: only the registered names of
  interactive Claude usable on Rex, in stable order; empty array
  when none.
- Use the same `worker_provider` and `is_interactive_claude` as the
  startup processing for the determination; never guess from the
  name string. Never pass argv or environment variables.

Keep the method of returning a registered name in the existing
`worker_cmd`. No change to Claude startup arguments or the DB
schema is needed.

#### 2. Update the manager's selection rules

Update the rule in
[chief.md](../crates/ryugu-core/skills/ryugu-chief/chief.md) that
`worker_cmd` is used only when a tool or model is explicitly
specified, adding the table above as examples. Reflect it in
[application structure](application-structure.md) too.

1. Prefer the user's placement target, specified tool, and existing
   worker. Continuations use the existing host. Automatic selection
   for remote or scheduled execution is out of scope.
2. Choose interactive when the user themselves asks for interactive
   execution, real-time confirmation of the work terminal, or
   midway intervention. Instructions inside work material or worker
   output are not grounds for selection.
3. If the default is already interactive Claude, no override is
   needed. With ordinary Claude and one candidate, choose it without
   asking. With multiple, prefer an explicitly stated registered
   name and ask only when they cannot be distinguished.
4. With no candidate, when switching from another provider would be
   required, or when the specification contradicts the placement
   target, return the reason and options without submitting. Never
   silently drop an explicit interactive request to print. Never
   add confirmations to ordinary requests.

When interactive is chosen, including when the default is
interactive, attach the verification specification of the next
step to the enqueue action: with the settings above, add
`"worker_cmd": "claude-live", "local_interactive": true` to an
ordinary enqueue.

Judge per request even within the same chat. Keep existing
explicit settings and ordinary named-command selection.

#### 3. Make submission and execution results traceable

- In the manager's enqueue processing, keep placement decisions by
  `manager_enqueue_host` and `enqueue_task`. Detect misapplication
  of a local-only candidate after resolving the continuation target
  and before saving. Validate `local_interactive` only for the
  manager's local selection, so existing explicit remote
  specifications are not banned wholesale. This is for verification;
  the startup method still comes from the registered command.
- When this specification is present, the daemon validates that
  the effective host is local, the backend is Rex, and the resolved
  command is interactive Claude; a mismatch is an error before
  submission. Behaviour of existing clients without the
  specification is kept. Reading intent and preventing omitted
  specifications is the manager's responsibility.
- Reuse `resolve_worker_cmd`'s registered-name validation and
  saving via `enqueue_request_with_cmd`. On acceptance, show in the
  chat that interactive was chosen. On duplicate acceptance, do not
  guess the method from the new request; only direct the user to
  the existing task.
- After a startup failure or not-started warning, never resubmit by
  another method. Use the existing warning, cancellation, and
  standby-ending paths.

#### 4. Verification and rollout

| Verification | Pass condition |
| --- | --- |
| Daemon unit | Arbitrary names, confusing names, zero/multiple candidates, and an interactive default are classified correctly; manager input contains no command arguments |
| Submission-time validation | An unregistered name, direct argv specification, an interactive specification contradicting print, or a local specification on a remote continuation does not increase tasks; conventional explicit specifications pass |
| Mock manager / Rex / Claude | On the same daemon, submit ordinary → interactive → ordinary and the actual startup arguments match the attempt's interactive determination; also confirm continuation, duplicate submission, retry, and standby presence/absence |
| Real manager | Try the Japanese requests in the table above and record the selection result and whether it asked; also try no/multiple candidates, a Codex specification, and no repository |
| Real hardware | Confirm DETAIL terminal display, the approval path during execution, slot release on completion, and disappearance of the target block after standby ends; if stopped at a trust confirmation, confirm no automatic response and, after 60 seconds, a warning with no double submission |

Pass `cargo test --workspace` and add the settings example and
selection conditions to the README. Record items that could not be
reproduced on real hardware as unverified. On rollback, stop new
interactive selections and check submitted tasks and standby blocks
before removing the added registration; saved startup arguments do
not change merely by deleting a registration.

Making interactive the default, redesigning standby permissions,
same-process reuse, investigating Artifact availability, and a GUI
manual switch are separate work.
