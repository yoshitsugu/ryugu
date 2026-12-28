# Ryugu daily usage flows

> Status: archived record. Kept as written at the time; panel names and flows may be outdated. Current guides: [running.md](../running.md), [philosophy.md](../philosophy.md).

For current controls and shortcuts, see [Daily controls](../../README.md#daily-controls).
Some examples below use older panel names. Open **Chat with Chief** with Alt+M
for reception and **Workers & queue** with Alt+5 for the full inbox and queue.

## Daily setup

- Keep the daemon running. Open the app when you need it.
- Send requests to Chief. The animated dots above the input show
  when a message is sending or waiting for a reply.
- Open **Today** with Alt+1 for questions, permissions, failed tasks and TODOs.

The chat follows new messages when you are at the bottom. Scroll up to
read earlier messages and return to the bottom to resume following.

## Usage limits

The bottom bar shows the percentage of each 5-hour and 7-day allowance
used by the local account. Small bars turn orange at 80% and red at 95%.
The ↻ marker shows the next local reset time beside each percentage.
Weekly limits also show the date (MM/DD). On narrow windows, hover for
reset times. With both providers active, the bars also hide at small widths.
Running workers share one entry per provider.
When all workers stop, the bar shows the most recently active provider.
Hover over a provider to see both usage bars, the percentage remaining,
the next reset and time left for each window, and the timestamp of the
local record. A tilde (~) marks
records older than 15 minutes. Expired windows disappear and a dash (—)
means no current limits are available.

Ryugu reads local records on worker changes and every 30 seconds during
work. Codex data comes from recent session logs under `$CODEX_HOME/sessions`
(default `~/.codex/sessions`). Claude needs a status line that writes
`$XDG_CACHE_HOME/claude-statusline/usage-api.json` (default under
`~/.cache`). A headless worker may leave that cache unchanged. Ryugu
makes no additional API calls and skips remote connections and workers.

## Queue management

Ask Chief to hold, resume, reprioritize, cancel or retry a task.
Queued rows show dispatch order by priority and then arrival, subject
to available workers and space limits. Done, failed and cancelled tasks
move to the archive after 24 hours. Use **QUEUE → show archive** to see
the latest 100 results. Ask Chief to archive a result early or
restore it for another 24 hours without re-running the task.

## Flow 1: Start the day

1. Open the app and check yesterday's remaining work from the marks in WORKERS.
   - Green dot for done, red square for failed, amber dot for attention,
     hollow circle for queued or idle. Hover over a mark for its status.
2. If an item needs attention (for example, it became unknown after a daemon restart),
   tell reception what to do.
   - Examples: "Requeue TEST2" and "Resolve test100 as failed."
3. Clear any remaining permission or question cards in INBOX first.
4. The worker limit is chosen from this machine's memory and shown in the
   WORKERS heading. To change it for the day, tell reception (for example,
   "limit 2" on a day with heavy work) or run `ryugu-cli limit --n 4`;
   `ryugu-cli limit --n auto` goes back to the automatic value.

## Add a personal TODO

In INBOX, click **+ TODO**, type a title and press Enter or click **Add**.
The TODO stays in this space until you select it and click **Mark done**
in DETAIL. Pending permissions and questions appear above TODOs.
You can also ask Chief to add a TODO. A running worker can add a
follow-up to its own space. The TODO stays after that worker exits.
TODO cards are excluded from Chief's inbox context and do not
start workers or trigger alerts. Requests made in chat remain in chat history.
Finish open TODOs before archiving the space.

A TODO can carry a Markdown detail, a priority (A, B, C), and a
"waiting for a reply" state. Today shows the detail formatted, lists
TODOs by priority, and offers **Edit** for the title, priority, state,
and detail. Headings, lists, checkboxes, links, code, and emphasis are
formatted; raw HTML and other syntax appear as typed, and only http(s)
links open. If the TODO changes elsewhere while you edit, your draft
stays, saving is blocked, and **Load latest** replaces the draft with
the current content. Use **Later** for TODOs that are not for today.

The CLI supports the same flow. Use the ID and revision printed by `inbox`.

```sh
ryugu-cli todo-add --title "Review the notes"
ryugu-cli inbox
ryugu-cli todo-done --request REQUEST_ID --revision 1
```

`todo-update` changes the title, detail, priority, state, links, and
external IDs of an open TODO; `--append-body` adds to the detail
without replacing it. `todo-cancel` closes a TODO without doing it,
and `todo-reopen` returns a done or canceled TODO to the list. Every
command takes the current revision and is rejected when the TODO has
changed since. An external ID (for example `jira:SITE/ABC-123`) can
belong to only one open TODO in a space. Changes appear in Handoff
with the title as it was at the time.

## Flow 2: Add a new request

1. Write the request in RECEPTION. Example:
   "Add tests for authentication."
2. Chief running on Claude Code infers the target and completion criteria from
   context. It asks a focused question only if an important detail is missing.
3. Clear requests enter the queue immediately. The simulated Chief
   treats ordinary messages as separate tasks without inference.
4. When a slot opens, a worker starts automatically (blue spinner). If a repository is
   specified, it works in a dedicated worktree and branch,
   `ryugu/<id>-a1`.
5. To abandon a request before it is queued, tell reception to cancel it;
   the request thread closes.

For example, ask "Read ~/current/TODO.org and recommend what to do next."
Chief running on Claude Code should preserve the path and omit the repository.
The worker uses a scratch directory. Check the host and file in the Inbox
before approving an external read. The path refers to the worker's home,
even when the GUI runs on a different computer. The worker should put
the recommendations and reasons in DETAIL's result, directly below the
task heading by default. These instructions rely on worker cooperation.

Keep each request to a unit one worker can finish in one attempt. Split
larger work into multiple tasks during the conversation with reception.

## Flow 3: Handle permission requests (the daily core)

1. When a worker waits for permission, its spinner becomes an amber dot and a card
   appears in INBOX with the worker's name and how long it has waited. The
   window title shows how many items need you. While the window is not
   focused, each new request also sends a desktop notification; clicking it
   opens the card, and you answer in the window. Finished tasks share one
   notification.
2. Selecting the card shows a structured view in DETAIL on the right:
   the decision needed, background, impact, and recommendation with its
   rationale.
3. Choose ✓ Allow if it looks right, or ✕ Deny if it does not. To proceed
   with conditions, write them in the comment field and choose ➤ Send.
   This answers the request as a denial. A Claude Code worker receives the
   comment as the reason and can retry in a way that meets the conditions.
4. Answering resumes the worker. Old cards expire, so the same request
   cannot be answered twice.

Each card is self-contained, so there is no need to visit the worker's
screen. For a difficult decision, the design lets you read only the
recommendation and impact.

## Flow 4: Answer a question

1. When a worker stops for a specification decision, an amber dot appears and a
   question card appears in INBOX.
2. Check the background and options, including the recommendation, in
   DETAIL; enter an answer in the comment field and send it.
3. The answer goes only to that worker. Other workers do not stop.

## Flow 5: Manage parallel work

1. Enter several requests in succession. They run concurrently up to the
   limit, and the rest stay queued.
2. Ask reception to prioritize, defer, or stop a task:
   - "Hold CSV speedup."
   - "Resume Add tests for authentication."
   - "Cancel TEST10."
   - For a failed task, say "Retry <task>."
3. To stop everything, use ⏸ (Pause) in the WORKERS heading. Running
   workers continue; only new assignments stop.
4. Check status by asking reception "What is the status?" or by viewing
   WORKERS.

## Flow 6: Review and integrate completed work

1. Unread results have a blue dot in QUEUE. Select one to see its result summary and the tail of
   the worker log in DETAIL; that clears the mark on every GUI connected to
   the daemon.
2. Artifacts remain in the worktree. Review the diff and commit or merge it
   yourself if it is acceptable; Ryugu does not merge automatically.
3. For a failed task, inspect the cause at the end of the log, ask reception to
   retry it, or rewrite the request as a new task.

## Flow 6.5: WORKERS, QUEUE, follow-ups, and DETAIL display

- WORKERS shows active workers, workers needing attention, standby workers,
  online adopted sessions and workers with open sidecars. Its counter shows
  reserved slots and the daemon-wide limit. QUEUE lists all requests.
  Select **Show all workers** to access earlier workers and their menus.
- When Chief expects follow-up work, the worker stays on **standby**
  after completion. This preserves its place in the list without holding
  an execution slot. Use **⋮ → End standby** to dismiss it. Its results
  remain in QUEUE and Chief can still reuse the worker.
- Give each new worker a lowercase kebab-case name of two or three words,
  such as `haskell-fibonacci`. If Chief forgets to name it, the daemon
  creates a fallback name from the title.
- Follow-ups such as "Show the code you just created" and "Fix that result"
  normally return to the most recent relevant worker. Even when phrased as a
  new request, do not create another worker if the work depends on an
  existing artifact or context.
- Ask Chief to change the DETAIL sections and their order.
  Examples: "Show only result, summary, and brief in DETAIL" and
  "Reset DETAIL to the defaults."
  Available sections are summary, brief, attempt, worktree, branch,
  worker_log, rex_session, blocks, result, changed_files, tests, and
  open_issues.

## Flow 7: End the day

1. Empty INBOX; do not leave decisions waiting overnight.
2. Running workers may be left as they are. If the daemon remains running,
   work continues after the app closes.
3. Return to Flow 1 the next morning. If the daemon itself was restarted,
   attempts that were running need attention, so requeue or resolve them as
   failed.

## Flow 8: Standing agents (scheduled tasks)

Submit the same task definition as a normal worker on a schedule.

1. Register it with reception in natural language.
   - "Every day at 9, check for dependency updates."
   - "Every 30 minutes, check CI status" or "Every 2 hours, <task>."
2. It appears with ⏰ under SCHEDULES in the lower center column.
3. At the scheduled time, it enters the queue as a normal task. Worker
   slots, INBOX, and result reporting follow the normal flow.
4. If the previous run has not finished, skip that occurrence rather than
   running it twice. Missed occurrences during downtime are not run in a
   batch.
5. Ask reception to "List scheduled tasks." Stop or delete schedules through
   the CLI (`ryugu-cli schedules`, `schedule-disable`, and
   `schedule-delete`) or through a real reception agent.

### Collect TODOs on a schedule

A schedule can gather what needs your action from mail, chat and issue
trackers and keep the TODO list current.

1. Create a schedule whose brief says where to look and which account
   is yours in each source (so your own messages are not taken for
   replies), then mark it:
   `ryugu-cli schedule-collect --schedule ID` (`--off` to undo). Only the
   operator can mark one; `ryugu-cli schedules` shows `[collects TODOs]`.
2. Each run gets the reporting instructions appended to its brief and
   submits candidates with `ryugu-cli todo-candidates --file -`. Tasks of
   any other schedule are refused.
3. Ryugu matches each candidate by `external_ids`:
   - no TODO yet: a TODO is added;
   - an open TODO: new links and the `update` note are appended. Its
     title, priority and existing detail stay as you left them;
   - a TODO you closed: nothing, unless the candidate reports
     `new_activity`. Then it appears in Today tagged "Reopen?" with
     **Reopen** and **Keep closed**. Collection never reopens it.
4. A run without open issues is archived without asking for review. You
   get one chat line only when TODOs were added or flagged, or an
   awaited reply arrived. A run that
   names a source it could not read stays in Review.

To wait for a reply, send the message yourself, then register the
thread on the TODO:
`ryugu-cli todo-update --request ID --revision N --wait-on slack:TEAM/CHANNEL/TS --last-seen TS`
(or tell Chief which thread you are waiting on). The TODO shows as
waiting. A collection run reads the awaited threads with
`ryugu-cli todo-waits`; when someone else has replied after `last_seen`,
the TODO returns to `todo` with the gist of the reply appended, once per
reply. Ryugu does not send messages and does not restart work by itself.

One call takes at most 100 candidates. A full TODO (16 links, 16 KiB of
detail) stops growing rather than failing the run.

The same intake imports an existing list: write the candidates as JSON
and run `ryugu-cli todo-candidates --file list.json --space NAME` as the
operator. External IDs make a rerun change nothing.

## Flow 9: Sidecars

With the Rex backend, use `▦` at the upper right of the selected worker to
start a sidecar in the same persistent session and worktree. You can view or
stop existing sidecars, use the shell and git presets, or start an arbitrary
command. You can also ask Chief, for example, to "Run the tests beside
this worker." Chief can start only the presets named under
`sidecar_cmds` in `~/.config/ryugu/config.json`; arbitrary commands are
started from the GUI or `ryugu-cli sidecar --command`. A preset runs in the
worker's worktree, so a test preset also runs whatever code the worker wrote
there. Closing a sidecar tab leaves its block in place; use `×` in the
popover to stop the block.

## Expected flow after connecting a real agent

- Reception becomes a real agent, such as Claude Code, and can split
  requests, infer repositories, and propose completion criteria.
- Workers run in Rex sessions, and Claude Code permission requests become
  INBOX cards directly (the Phase 0 spike has passed).
- DETAIL embeds the worker terminal so it can be operated directly when
  necessary.
- Voice input drafts reception requests and comments. It is not used to
  approve Allow or Deny.

## Flow 10: Adopt Rex sessions, use remote hosts, and hand off

- Use ⇲ at the upper right of the UI to choose a host (local or a configured
  remote host) and adopt an existing Rex session as a worker. From the CLI,
  use `ryugu-cli rex-sessions` and `ryugu-cli adopt --session LABEL`.
- For remote placement, choose the host in the selector beside the chat
  input before sending the request. The selection is sent as structured
  data and is authoritative for new workers; follow-ups stay on their
  existing worker's host. From the CLI, use `ryugu-cli chat --host build
  --text ...` or `ryugu-cli enqueue --host build ...`. The `repo_path` is a
  path on that host.
- To continue on another device, use `⋮` at the right end of the worker row
  and choose Handoff, or use 📱 at the upper right of the UI, to check the
  host and session label. Open that session in the Rex client. From the CLI,
  use `ryugu-cli handoff --worker ID`.

## Flow 10.5: Spaces

A space keeps one area of work apart: its own conversation with Chief,
workers, INBOX and schedules. Everything from before spaces is in the
`default` space. Worker slots and the worker limit are shared by all
spaces.

1. Add a space: `ryugu-cli space-add --name work [--icon I] [--color C]
   [--repo PATH] [--host H] [--instructions TEXT] [--cap N]`. New workers that
   Chief starts in this space run on its host, and Chief uses its
   repository when a request is about it. `enqueue` and schedules do not
   use them. The instructions go to Chief on every turn.
2. Work in it with `--space work` on `chat`, `chat-log`, `status`,
   `inbox`, `enqueue`, `adopt`, `schedule` and `schedules`, or set
   `RYUGU_SPACE=work` for a shell. Without either, commands use
   `default`.
3. `ryugu-cli spaces` lists the spaces with what waits in each.
   `status` and `inbox` name the space and how many items need you
   elsewhere. `chat` and `chat-log` mark the replies they print as
   read.
4. Change a space with `ryugu-cli space-set --space work [--name N]
   [--icon I] [--color C] [--repo PATH | --repo ""] [--host H]
   [--instructions TEXT] [--cap N | --cap none] [--mute | --unmute]
   [--position N]`. `--cap` limits how many of the space's tasks run at
   once (1 to 64); its other tasks wait while other spaces' tasks start,
   inside the shared worker limit; `--cap none` removes the limit. A cap
   stops no task already running, such as one of a worker moved in. A
   muted space shows no blue dot and sends no notification when work is
   done. Failures still send a notification, and what needs you still
   shows its number and sends one. `--position` moves it in the rail,
   counting from 0.
5. `ryugu-cli space-move-worker --worker ID --space N` moves a worker,
   with its tasks and what it asked you, to another space.
   `ryugu-cli space-archive --space N` takes a space off the rail once
   none of its tasks is queued, held, running or waiting on you, its
   Chief has no turn queued or running, and no sidecar is open; the
   default space cannot be archived. Its workers, tasks and chat are
   kept. Its schedules wait, and enqueueing to its workers, opening a
   sidecar on one, or retrying or resuming its tasks is refused until it
   is back.
   `space-unarchive --space N` brings it back at the end of the rail; a
   schedule that came due meanwhile runs once right away. The GUI's
   archive dialog shows this command with the space's id, which also
   tells apart archived spaces of the same name.
6. In the GUI, the rail at the far left lists the spaces of the
   connection. A number marks what needs you in a space and a blue dot
   something new there. Click a space, or press Ctrl+1 to Ctrl+9, to show
   it. Ctrl+Shift+Down and Ctrl+Shift+Up go to the next or previous space
   that needs you, or else to one with something new. Each space keeps
   its selection, open tab, chat position and unsent text while another
   one is shown. The rail's + adds a space. Right-click a space to edit
   it (name, icon, color, instructions, repository, placement and tasks
   at once), move it up or down, mute it, mark all of it as read, or
   archive it; with the keyboard, focus it and press the Menu key or
   Shift+F10. A muted space is drawn faded. A worker's ⋮ menu moves it
   to another space.
7. Chief's title also opens a menu of the spaces, with the shown
   space's Edit, Mute, Mark all as read and Archive. Hide the rail from
   the ⚙ menu (Show spaces) or with Ctrl+Shift+S; the status bar then
   adds what needs you in the other spaces. Notifications come from every
   space, name it while there are two or more, and open the item in its
   space.

## Flow 11: Move the control device from desktop to laptop

1. Leave the daemon and Chief state running normally on the desktop.
2. Start `ryugu-app --profile desktop` on the laptop. The GUI starts SSH Unix
   socket forwarding and becomes Connected after an authenticated handshake
   and snapshot retrieval.
3. Check the destination, state, and last update time at the left end of the
   status bar. Example:
   `🖥 Remote: Desktop ● Connected · updated 19:52:10`.
4. If the desktop is asleep, powered off, or unreachable over SSH, the state
   becomes Disconnected and changes are disabled. Use `Reconnect` when
   needed, or explicitly switch to `⌂ Local`. Local is a separate state on
   the laptop daemon; desktop state is not synchronized to it.
5. If the response to a message to Chief or diff comment is lost, retry with
   the same operation ID to avoid duplicate execution. Inbox answers and
   terminal input are not resent automatically; refresh and check the state.

See `docs/application-structure.md` for initial profile setup and token
revocation.
