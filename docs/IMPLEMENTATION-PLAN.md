# Implementation plan

Ordered work queue. Each item lands as its own branch and pull
request, merged after CI passes. Design decisions that gate later
items come first.

## 0. Independent PR review gate (in progress)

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
See [PR review gate](PR-REVIEW-GATE.md).

## Design decisions first

### A. TODO data model

Extend the INBOX TODO payload instead of adding a table: `body`
(Markdown, 16 KiB cap), `priority` (A/B/C), `state`
(`todo`/`waiting`; done and canceled reuse `answered`: done keeps
the existing `{"done":true}` answer, canceled is
`{"outcome":"canceled"}`), `links` (display URLs), `external_ids` (normalized
dedupe IDs, kept separate from display URLs), and `task_ids`.
Updates use revision-checked optimistic locking. Reopen returns
`answered` to `open`, clears `remind_at`, keeps decision history,
and is rejected when an open TODO already carries the same
external ID. Done/canceled TODOs stay findable by external ID so
collection does not resurrect them. The snapshot carries the full
payload for now; trim only if size or rendering demands it.
Personal TODOs live in a dedicated space; cross-space handoff is
manual until it hurts often enough.

### B. When Chief runs

Chief does not start autonomously at first. Collection workers
return structured update candidates that the daemon validates and
applies. Chief writes TODOs only in user conversation turns.
Event-driven Chief turns are designed later, with dedupe,
recursion, and rate limits as their own problem.

## Order

1. **Multiline Chief input, stage 1** (small): shared multiline
   widget (TextView in a scrolled window, 1-8 lines, Enter sends,
   Shift+Enter / Ctrl+J newline, IME composition Enter does not
   send) for the Chief chat and Today free answers. Keep drafts on
   send failure. Cap total input bytes in the daemon so long
   pastes cannot exceed OS argument limits. History and `@` path
   completion are later stages; `/` commands are out of scope.
2. **Digest-pending display** (small): daemon tracks attempts
   being summarized in memory; snapshot results carry
   `digest_pending`. GUI shows "summarizing" with the raw output
   dimmed, not folded, and swaps in the digest without losing
   scroll position. Counts and notifications unchanged. Failure
   reasons are stage 2.
3. **TODO model (A), then GUI detail**: Today detail pane with
   Markdown preview (pulldown-cmark to Pango markup; headings,
   lists, display-only checkboxes, links, code, emphasis; raw
   HTML and unsupported syntax shown verbatim; escape everything;
   http(s) links only) and TextView editing with draft protection
   against polling redraws and revision conflicts. "Today" scope
   uses the existing snooze (`remind_at`) for now.
4. **Chief TODO operations**: Chief input includes the space's
   TODOs (open, plus done/canceled in the last 24 hours) with id,
   revision, title, priority, state, body head and size, task_ids.
   One `todo_op` action (create / update / append_body / done /
   reopen / cancel / snooze via the existing remind). No full-body
   replacement from Chief, only appends. Stale revisions are
   rejected and surfaced, never retried automatically. `enqueue`
   gains an optional `todo_id`. Chief edits TODOs only when asked
   and proposes completion instead of marking done itself. Changes
   are recorded in `events` with actor, revisions, changed fields
   and previous values; no undo operation.
5. **Digest link extraction, stage 1**: extract link candidates
   from all fields of the current report (not just the summary),
   covering GitHub issues, Jira (configured base URL), and Slack
   permalinks. Only the current report is a source, so a digest
   still cannot invent URLs. Related-task history is stage 2 and
   only then are resolved references stored with the digest.
6. **Autonomous secretary split**: diff detection (new items,
   state changes) is a non-LLM script; wording (TODO detail,
   priority) is a worker only when something meaningful changed;
   storage, priority, and notification pacing stay in Ryugu.
   Workers submit update candidates; only tasks from the
   configured collection schedule may update existing TODOs, and
   only by adding links and appending body. Collection completion
   does not notify; additions and reopen candidates notify once.
   One schedule; any fetch failure fails the task so "nothing new"
   and "fetch failed" stay distinguishable. TODO.org migration
   feeds the same intake read-only and is reconciled before any
   switch-over; originals are kept.
   As built: the intake, the collection mark on a schedule, reopen
   candidates and the notification pacing exist. The non-LLM diff
   script does not: the collection worker reads the sources itself,
   and a run that could not read one reports it as an open issue,
   which keeps the result visible, instead of failing the task.
7. **Waiting on replies**: TODO `state = waiting` with the target
   external ID and `last_seen`; detection rides on the diff
   script; a new reply from someone else flips it back to `todo`
   and appends a summary via the candidate intake. Returning to
   work is manual (standby continuation or a new brief built from
   the TODO). Sending from Ryugu is stage 2, behind approval.
   As built: `waiting_on` and the reply candidate exist; telling
   the user's own messages from a reply is left to the collection
   worker's brief until the diff script exists.
8. **Worker terminal input unification** (small): focusing the
   terminal view accepts typing, paste, and existing keys
   directly. Whether Chief may relay answers to a running
   worker's non-permission questions is a separate decision.
   VTE only if these prove insufficient, after checking what Rex
   can stream.
9. **DB/terminal access for workers** (separate design): first a
   limited DB path (read-only MCP server or scoped script via
   worker profiles; user-held tunnel plus read-only credentials
   when only the user's terminal has a route). Generic terminal
   lending only when a real case demands it, documented as
   protection against mistakes by a trusted worker, not a
   permission boundary.

Items 1 and 2 are independent and can land in either order. Items
3-4 depend on A; 6-7 depend on A and 4.
