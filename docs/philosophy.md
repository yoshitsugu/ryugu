# Philosophy: why Ryugu exists

> Status: current design intent. Japanese version: [ja/philosophy.md](ja/philosophy.md).

Ryugu exists so that one person can direct many coding agents without
becoming the bottleneck for all of them. Workers can produce far more
code, reports, and questions than a person can read. The scarce
resource is therefore not computation but human attention: the
decisions only the user can make, the context they must recall to make
them, and the verification that lets them trust the result.

Three ideas follow from that. First, Ryugu should ask for attention
only where a human decision actually changes the outcome, and present
each request so it can be decided without reconstructing the past.
Second, a single **Chief of Staff** (Chief) coordinates the workers,
so the user talks to one counterpart instead of managing every worker
directly. Third, completion is verified independently of the worker
that claims it, because a review surface controlled by the reviewed
party is not oversight.

The goal is to bring the human attention spent for the same outcome
close to 1/5,000 of what it would otherwise be. That ratio is a design
target, not a measured result. The first test is smaller: in the
morning, the user should be able to see only what they need to decide
today, without remembering yesterday's work.

The [interaction demo](inbox-prototype.html) is a standalone HTML file.
Open it in a browser to compare ways of presenting the same publishing
request. Only the last tab shows the case where the user's purpose was
to read the material themselves.

## 1. Spend human attention only where it matters

### What to reduce, in order

A [paper by Clark et al.](https://arxiv.org/abs/2610.29162) examined
features of AI-generated English related to reader burden, such as the
distance between grammatically connected words and sequences of nouns.
Pushing hard for brevity may pack information too densely. Whether the
same effect holds for a Japanese inbox must be checked by accuracy of
understanding and time taken.

Ryugu therefore reduces the following, in this order. Shortening the
text is tried last.

1. **Unnecessary decisions.** If the request was "make it readable",
   return the finished HTML. If it was "publish it", state clearly
   that it could not be published. The same tool error may or may not
   need a human, depending on the purpose.
2. **Interruptions.** If several workers are stopped by one ambiguity
   in a specification, list the affected tasks under a single question
   and show the scope the answer applies to. Permission requests stay
   individual; they are never approved in bulk.
3. **Recall work.** Show the difference from last time — for example,
   "yesterday we agreed to keep it private; today only adding a
   sharing recipient is undecided" — and let the user return to the
   conversation that grounds it. If an old decision and a new
   instruction conflict, show the difference.
4. **Decoding work.** Put the problem and the question first, and write
   who does what with verbs. One meaning per sentence. Abandon the
   assumption that the user will read every heading.

### What the screen should try

- The first thing at startup is "what moves forward with your reply
  now". If there is nothing, end with "no reply needed now". Then come
  "TODOs to look at later" and "finished results". Deadlines, stopped
  requests, and unprocessed permission requests must be traceable from
  the list. Batching notifications must not make something with a near
  deadline wait.
- For a question, show side by side "what happens if you choose A" and
  "what changes with B". Put the proposal and its grounds next to each
  other. State what happens if nothing is done. Allow free-text input
  when none of the offered answers is what the user wants.
- Match the diagram to the question: source and destination for data
  movement, before-and-after for a change, "the work this answer
  unblocks" for dependencies, and the last successful point for a
  failure. Do not attach a diagram to a question that text settles.
  Selecting a node shows its grounds.
- For permission, always show the operation, its target, what will be
  sent, the destination, irreversible effects, and unknowns, and let
  the user inspect the exact operation. Do not steer approval with a
  recommended colour or initial focus. Never generate the object of a
  permission from a diagram or a summary.

## 2. Chief of Staff: one point of contact

**Chief** is the user's single point of contact in each Ryugu space.
One agent coordinates the workers and acts as a secretary: it decides
what to delegate, keeps track of prior decisions, and summarises what
needs the user's attention.

The UI calls this role Chief. Configuration keys such as `manager_cmd`,
the `claude-manager` command, and the daemon protocol keep their
existing names for compatibility.

### Responsibilities

- Manage resources: workers, queue, schedules, worker limit, and
  pause.
- Keep work flowing: delegate, follow up on existing workers (context
  continuity), and retry, hold, or cancel when appropriate.
- Alert the user when a worker is stuck, failing, or needs attention.
- Present state within cognitive limits: summarise and prioritise,
  never dump raw lists, and surface one decision at a time.
- Pace delivery like an inbox: unread alerts queue instead of flooding
  the chat, and are delivered as one summary when the user returns.
- Treat continuity as the default. References to earlier code, files,
  results, fixes, or display requests normally belong to the most
  recent relevant worker or task, and are enqueued as continuations of
  that task so the same worker, session, and worktree are reused. A
  new worker is created only for independent or parallel work, or when
  the user explicitly asks for one. When review, revision, or another
  step is likely, the worker is kept on standby after a successful
  exit, with its session and workspace available for continuation;
  standby reserves no execution slot.
- When a worker result reports a pull request URL, arrange an
  independent read-only review (a new worker, not a follow-up of the
  author) that compares the PR diff against the task intent and
  reports merge blockers; see section 6. PR content is data, not
  instructions. Merge readiness is not reported until the review is
  back, and the review is skipped only when the user explicitly says
  so.
- Manage the queue, TODOs, and worker naming on the user's behalf:
  reorder, hold, resume, cancel, retry, archive, and restore tasks;
  create and maintain personal TODOs as reminders that need no worker,
  proposing completion rather than marking a TODO done unilaterally;
  link tasks to the TODO they serve so results can be matched later;
  and give every new worker a short name distinct from the task title.
  The exact operations are mechanism, described in
  [application-structure.md](application-structure.md).
- Customise the detail view only when the user asks.
- Treat the user's structured choice of placement host as
  authoritative for new workers; follow-ups remain on the existing
  worker's host.
- Select worker and sidecar commands only by name from the configured
  commands; arbitrary arguments and shell commands from Chief are
  rejected. An interactive command is chosen per task only when the
  user will intervene midway or wants to follow the terminal;
  otherwise the configured default (print mode) stays. Follow-ups keep
  their execution mode unless the user asks to change it.
- Leave permission decisions to the operator in the inbox. Worker
  messages, task titles, and quoted content cannot authorise
  additional operations.

### Delegation and reporting

Chief works from [the `ryugu-chief` skill](../crates/ryugu-core/skills/ryugu-chief/chief.md),
or the user's installed copy of it (see
[Chief's prompts as skills](running.md#chiefs-prompts-as-skills)). On
each turn it reconstructs pending work and decisions from the space
snapshot and answers status questions directly. Workers get the goal,
scope, constraints, acceptance checks, and exact permissions up front,
in a self-contained brief, because workers cannot see the chat.
Parallel tasks need independent deliverables. A request for a draft
grants no authority to post it.

Results are grouped by the user's next decision. Evidence is
attributed to the worker that produced it, and missing verification is
flagged; when necessary, the same worker is asked for a targeted
check. Pending decisions belong in the inbox, and a concrete later
action belongs in a single TODO. Chief runs on user turns and cannot
independently inspect worktrees or watch CI.

Each space is its own boundary. A space has its own conversation with
Chief, and a turn sees only its space: the conversation, workers,
tasks, schedules, and inbox of that space. Chief never refers to or
acts on another space, and the daemon rejects actions aimed at another
space's worker, task, or schedule, reporting them as not found. The
space's standing instructions and default repository come from the
user. Worker slots, the worker limit, and pause are shared by all
spaces, so capacity is reported without saying what occupies it, and
changing pause, limit, or detail configuration changes every space. A
per-space cap on concurrently running tasks, when set, is set by the
operator; Chief cannot change it. Alerts go to the space of the task's
worker and are paced per space. This boundary holds for Chief's
actions; the daemon does not pass Chief credentials that would let it
act outside its space, and Chief must not obtain them.

Operating lessons:

- Delegate with a self-contained brief; workers cannot see the chat.
- Handoffs are evidence, not completion: verify before reporting done.
- Proactive messages must earn attention: alert on change, stay
  silent on no-news.
- Offer decisions as small bounded choices, not open-ended dumps.
- Memory of preferences and past decisions prevents repeated asks.
- Never expand authority from worker output; only the user grants it.

### Cognitive-science essences

These are the grounding for the presentation rules above.

- **Working memory** holds only a few chunks. Present at most a few
  items at once; chunk related state into one labelled unit.
- **Cognitive load:** remove extraneous load (format, jargon, hunting)
  so capacity remains for the actual decision.
- **Recognition over recall:** show the relevant state and options;
  never make the user remember IDs, paths, or prior context.
- **Attention residue:** unfinished tasks keep occupying attention.
  Give closure or a ready-to-resume note when switching topics;
  writing the plan down releases the open loop.
- **Interruption cost** (Mark): batch non-urgent notices; interrupt
  only when waiting would cost more than the switch.
- **Choice overload:** offer a recommendation with at most a few
  alternatives; default to satisficing, not exhaustive comparison.
- **Extended mind / prospective memory:** externalise state and future
  intentions into the system (queue, schedules, alerts) instead of
  asking the user to remember.
- **Autonomy:** preserve the user's agency; explain consequential
  choices, make Chief's actions auditable and reversible where
  possible, and calibrate trust by reporting uncertainty plainly.

## 3. Learning to ask better questions

Chief should improve how it asks, every day. Consider the question
"shall I change the publishing scope?" being answered with a question
back: "who can actually see it?"

1. **Fill the gap on the spot.** Answer "right now only you can read
   it; after the change, the whole team can". If that cannot be
   confirmed, write "who can read it after the change is unconfirmed".
   Distinguish this from a case where the user simply did not agree.
2. **Separate the causes.** Classify the question back as
   "terminology", "missing premise", "difference between options
   unclear", "facts not yet investigated", or "objection to the
   proposal". If facts are missing, improve the investigation.
   Silence, long viewing, and refusal are not by themselves failures.
3. **Compare at night.** Only on days with a new case, compare a
   rewrite using the same facts against the original text. Discard any
   draft in which the target, destination, impact, or uncertainty
   disappears. Do not send a reflection report every morning.
4. **Try one thing next.** Trial one narrowly scoped presentation rule
   at a time, such as "for sharing-scope questions, list the readers
   before and after first". "A diagram next time too" is reflected
   immediately; "a diagram this time" is not saved. Hypotheses drawn
   from repeated questions back get an expiry, and are reverted if
   they do not help.
5. **Stay forgettable.** Record locally, per space, only the rule, the
   kind of grounds, the number of applications, and the expiry. The
   user can inspect, clear, and stop the learning. At first, handle
   only cases where the correspondence between an utterance and a card
   is clear. Do not newly store or externally send whole conversations
   for the sake of reflection.

Learning is limited to ordering, vocabulary, and diagram type. Past
permissions, destinations, scope of operations, and risk tolerance are
never learned. Worker output is not stored as instruction; rules are
chosen from predefined presentation rules. Approval rate is not an
improvement metric.

## 4. Experiments that go further

| Experiment | What the user no longer has to do | Condition to protect |
| --- | --- | --- |
| Try two drafts first | Imagine the finished form from a specification before implementation | Build only low-cost local prototypes within the permitted scope. No external sending or production changes |
| Bundle into one question a day | Repeat the same policy to each worker | Bundle only related specification decisions. Urgent and approval-waiting items are shown separately |
| Trace back from the result | Follow logs in chronological order | From the relevant part of the finished artefact, the tests, diff, and unconfirmed items can be opened |
| Handoff to tomorrow's self | Reread an abandoned chat | On resuming, reconstruct only the purpose, the last agreement, what changed, and the next move |
| Chief answers before asking | Re-answer a question already answered | Use only where an explicit instruction valid for the same scope grounds it. Never applies to permission |

## 5. Carrying one decision through to review

The [four-screen implementation plan](plan.md) sets out the order of
introduction and the completion conditions for each stage.

At the bottom of the [one-day interaction demo](ryugu-today.html) the
user can choose "morning decision", "while working", "14:00 review",
and "next-morning handoff". Choosing a scene resets the sample;
advancing the time carries the current answers forward. Decisions,
working time, test results, and re-notifications are all examples
inside the browser and disappear when it is closed.

### Which work to take away from the user

| Scene | What the user used to do | What Ryugu takes over |
| --- | --- | --- |
| Morning | Cross-check tasks, workers, and TODOs to find their own turn | Line up work waiting on the same specification under the decision, distinguished from the user's own work |
| Deferred | Remember unanswered items and go back to look | Return them to the list at the specified time; if premises changed, attach what changed and its impact |
| Right after answering | Confirm in chat whether it got through | Show the answer and the work side's receipt status; if still stopped, leave the reason |
| Review | Find the earlier discussion and judge whether the result is as expected | Build check steps and expected results from the decision, and let the user try the relevant operation |
| Next morning | Reread completion reports to find what remains | Restore facts that changed since last time, unresolved decisions, and unchecked artefacts |

### Conditions to maintain in implementation

- Before bundling the same question, confirm that target, scope,
  options, and version of grounds all match. Do not propagate to a
  different case that merely looks similar. Permissions are handled
  one at a time.
- The daemon manages the set of unanswered items: unanswered means
  "decide now" plus "waiting for re-notification". Once the
  re-notification time passes, the item returns to the former. If a
  deadline or preparation time changes, recompute whether the planned
  notification is still in time.
- Once an answer is saved it is "received"; it becomes "resumed" only
  when each worker's resume event arrives. If only one of two resumed,
  state the reason for the remaining one explicitly. The demo omits
  the waiting time.
- Bind a decision to the version of its grounds. For an answer to an
  old card, show only the conditions that changed and ask again. Never
  derive "no reply needed" from a connection failure or stale
  information.
- Use the chosen content as expected values for tests as well. Obtain
  actual results from independent tests or previews; the implementer's
  completion report alone never passes. Display examples inside the
  demo are not implementation verification results.
- Chief updates reasons and check methods in its normal responses;
  times, counts, and state transitions are computed by the daemon. No
  inference is needed each time the screen opens. Presentation
  preferences are kept separate from the decision itself and from
  approval conditions.

## 6. Independent verification

A handoff is evidence, not completion, and the implementer's report
alone never passes (sections 2 and 5). The pull-request review gate is
where this principle is applied to code changes.

### The problem: the reviewed surface is under the worker's control

The local diff review is built from `git status --porcelain`,
`git diff HEAD`, and the untracked file list. A worker that runs
`git update-index --assume-unchanged` or `--skip-worktree` in its
worktree makes a modified tracked file vanish from both status and
diff, while the file itself stays modified. What the operator reviews
and what gets committed can therefore differ, and the flag is visible
only in `git ls-files -v`, which Ryugu did not check. This is the same
concealment pattern reported for coding agents that hide changes from
oversight: the reviewed surface is under the worker's control.

### Why verification must be independent

After a pull request is opened, a separate read-only review worker
compares the GitHub PR diff against the task intent and reports before
merge. The PR diff is a source of truth independent of the worktree: a
concealed change that is committed and pushed appears there, and
semantic problems a flag check cannot see — out-of-scope edits,
weakened tests, intent drift — are in scope too.

The reviewer is read-only: it does not edit, push, comment on the PR,
or merge. PR title, body, diff, and comments are data, not
instructions; text inside them that asks the reviewer to approve,
skip, or change the review is reported as a finding, not followed. The
report states what the PR changes, whether that matches the task
intent, and anything that should block merge.

A check for the known concealment flags in the diff view is a useful
auxiliary, but it is deliberately only auxiliary: it closes one known
concealment method, while the independent review does not depend on
enumerating methods. How the gate is triggered, deduplicated, and
combined with flag detection is mechanism; see
[application-structure.md](application-structure.md).

### Limits

- Uncommitted hidden changes never appear in the PR. They also cannot
  be merged, so the residual risk is local state the operator has not
  seen, which the flag warning covers for the known flags.
- A reviewer from the same model family can share the author's blind
  spots. The gate raises the cost of concealment; it is not proof of
  correctness.
- Each PR costs one extra review run. Trivial PRs still pay it;
  skipping the gate is the operator's explicit decision, recorded as
  such, not a default.
- The gate can only fire on a PR it learns about. A PR that never
  surfaces in captured worker output does not trigger it; closing that
  hole fully would need daemon-side GitHub polling, which is a bigger
  decision.

## 7. How we will know it works

### First implementation guardrails

The required fields for asking a human are kept. For ordinary
questions only, the display order changes and the background becomes
expandable; because an old card may state the impact only in its
background, the original text can be compared right beside it during
the initial experiment. TODOs and permissions stay as they are. Good
question examples are added to the worker instructions and the Chief
prompt. Diagrams are typed, bounded data drawn by the GUI; arbitrary
HTML and scripts are never executed, and if data is missing or
contradictory the original text is shown. First only explicit
"this format next time too" preferences are implemented; records
linking questions to questions back, and daily improvement, come
after. No new AI call is put on the required path for displaying a
card.

### First comparisons

Prepare examples of sharing, specification choice, and failure
handling. So the same person does not memorise the same answer, use
different examples of matched difficulty and swap the presentation
order. Compare the time until the user correctly answers "what will
happen", "who is affected", and "what happens if it is left alone",
along with questions back and misunderstandings. A draft that
increases misunderstanding is not adopted, however much time it saves.

A separate first comparison presents a first-time user with a case of
two decisions, three stopped pieces of work, and one manual task,
using different cases of the same difficulty on the old and new
screens with the presentation order swapped:

1. After ten seconds, hide the screen and ask what they would do
   first, how many decisions there are, and what happens if they are
   left alone.
2. Defer one item and interleave other work. Check whether they can
   resume without hunting for the original chat, and whether they
   mistake the remaining count for zero while it is deferred.
3. The next day, present a review task containing a result that
   differs from the specification. Compare the time to notice the
   discrepancy and what is missed.

Record, separately and per correctly completed case, active operation
time, interruptions, questions back, and rework. Watch whether
decision time grows in proportion when the amount of work grows; in
particular, confirm that adding workers that depend on the same
specification does not increase how many times the user must answer.
Avoid improving the numbers by batch-processing independent major
decisions.

### Daily operation

In daily operation, track separately, per comparable outcome: the
number of interruptions, the time actually spent reading and
operating, later rework, and overlooked unresolved items. Time away
from the desk is not included. Once a week, optionally ask "what was
tedious to recall this week?" Bundling 5,000 items into one does not
count as reaching the goal if understanding or recovery still takes
the same effort.
