# Why Ryugu Needs a Daemon and How to Switch Operator Devices

> Status: archived record. Kept as written at the time; the daemon and remote GUI described here are now implemented (see [application-structure.md](../application-structure.md)). Version numbers below predate the 0.1.0 version pin.

Target version: Ryugu v0.15.1  
Status: The daemon and the Phase 1A/1B remote GUI are implemented. Phase 0 verification on a real desktop/laptop, real SSH, and real Rex is not yet complete, and the decision to offer this as a supported feature is conditional on that verification.

## 1. Conclusion

Keep the current single `ryugu-daemon` so that Ryugu's task management, Inbox, execution slots, schedules, and audit history are independent of the lifetime of the GUI and the manager.

- The **Rex server** is the execution foundation that holds worker terminals, processes, sessions, and screen history.
- **`ryugu-daemon`** is the control foundation that manages the manager conversation, task queue, worker limit, Inbox, schedules, and state history; it is the source of truth for structured state.
- The **Ryugu GUI** is a client that displays daemon state and sends user operations to the daemon.

Here, "a daemon is needed" means that, if the current Ryugu requirements and operating model are to be maintained, a persistent control service independent of the GUI and the LLM is required. This is not the general claim that it would be impossible to implement without a physically separate process, but there is no reasonable basis for changing the current architecture.

When moving the workplace from a desktop PC to a laptop, do not copy the manager or SQLite to the laptop. This is not a state migration; it is a **switch of operator device**.

> Leave the manager, `ryugu-daemon`, and SQLite on the desktop PC. On the laptop, run only the Ryugu GUI and connect to the desktop-side daemon through an SSH-forwarded Unix socket.

v0.15.0 implemented connection profiles, SSH Unix socket forwarding, asynchronous IPC, controls for the disconnected state, idempotency for manager sends and diff comments, and manager turn management. This has been verified with fake SSH forwarding, but has not yet been checked in a real SSH environment.

Use Rex for worker sessions, sidecars, and terminal handoff. Route connections to the Ryugu daemon through SSH.

## 2. Terminology and current architecture

### 2.1 Rex server

The Rex server holds processes such as workers and shells as sessions/windows/blocks. It is designed so that server-side sessions and terminal history continue even if a client disconnects.

Ryugu mainly delegates the following to Rex:

- A persistent session for each worker
- An agent block for each attempt
- Sidecar blocks for tests, logs, development servers, and the like
- Terminal screen capture and input sending
- Program status such as working/blocked/done via OSC 7501
- Notifications via Rex events for block exit, session loss/restoration, and the like
- Handoff, in which the same worker session is opened from a Rex client on another device

Rex is strong on terminal and process execution state, but it does not carry the meaning of Ryugu-specific task management or permission cards.

### 2.2 `ryugu-daemon`

`ryugu-daemon` is the resident process responsible for Ryugu's overall state and control. State is stored in SQLite.

Its main responsibilities are as follows:

- Storing the manager conversation and starting the manager for each request
- Accepting tasks, queueing them, and managing priorities
- Worker limit and execution-slot reservations
- Managing the correspondence among workers, attempts, worktrees, and branches
- Managing reuse of the same worker/worktree/Claude Code session for continuation tasks
- Holding Claude Code permission requests and questions as structured Inbox cards
- Matching by request ID and revision so that an Inbox answer takes effect only once
- Scheduled execution of standing agents
- State transitions for worker result reports, failures, cancellations, holds, and retries
- Recording external operations in the operations outbox and not blindly resending them when the result is unknown
- State reconciliation on daemon restart, and holding/resolving unknown attempts
- Placing workers on local/remote hosts
- Accepting operations from the GUI, CLI, manager, and workers, with role separation
- Holding audit events and alerts

The manager itself is not a resident process. Each time the user sends a message, the daemon starts the manager command and passes it the conversation history stored in SQLite and the current task state. Therefore, the source of truth for the manager state to be carried over is not the manager process, but the daemon-side SQLite.

In v0.15.0, manager turns are processed serially in FIFO order of acceptance, and sends are made idempotent with operation IDs. On restart, processing resumes for turns that were queued, while turns that were running are held as `unknown` and are not replayed automatically, because they may have been partially executed.

For the Inbox as well, an answer being recorded in the DB and the Claude Code-side hook receiving and applying that answer are separate things. In the GUI, do not conflate "answer recorded" with a state change on the execution side.

### 2.3 Ryugu GUI

The Ryugu GUI does not hold the source of truth for persistent state. It obtains a snapshot from the daemon and displays it, and sends manager sends, Allow/Deny, worker operations, and the like to the daemon.

On the other hand, selection state, unsent input, diff line selection, open tabs, and display settings are GUI-local. These are not automatically restored on another device.

Even if the GUI is closed, the daemon and workers continue to run as separate processes. However, OS logout, stopping the systemd user service, and the lifetime of the Rex server are separate conditions.

### 2.4 Overall picture

```text
Ryugu GUI / ryugu-cli
          │
          │ Unix socket IPC
          ▼
   ryugu-daemon ───── SQLite
          │             ├─ manager conversation
          │             ├─ task queue
          │             ├─ workers / attempts
          │             ├─ Inbox cards
          │             ├─ schedules
          │             └─ audit history
          │
          ├─ starts the manager command for each request
          │
          ▼
      Rex server
          ├─ worker session
          │    ├─ agent block
          │    └─ sidecar blocks
          └─ terminal screen / history / events
```

## 3. Why a daemon is needed

### 3.1 Rex alone cannot satisfy Ryugu's requirements

If the goal were only to open multiple terminals and reconnect from another device, the Rex server alone would be sufficient. In that case, the Ryugu daemon would be unnecessary.

But Ryugu's requirements are not limited to terminal management. The following must be handled deterministically and persistently:

- Limit the number of workers running at the same time
- Hold tasks exceeding the limit in a queue
- Aggregate permission waits and questions as structured cards with the material needed for a decision
- Not answer the same permission card twice
- Run schedules even while the GUI is closed
- Distinguish whether a worker reported a result or merely exited
- Fail safe with work whose state is unknown after a process or daemon restart
- Return continuation tasks to the same worker and worktree
- Leave an audit record when the manager answers a low-risk permission on the user's behalf

These cannot be expressed with Rex sessions/blocks/program status alone. Rex events can serve as observational material, but they do not become the source of truth for task state, permission answers, or execution-slot reservations.

### 3.2 Holding state in the GUI is fragile

An architecture without a daemon, in which the GUI holds SQLite and the scheduler, is theoretically possible. But it has the following problems:

- Closing the GUI stops queue submission, schedules, and acceptance of Inbox answers
- Opening the GUI simultaneously on the desktop and the laptop causes state updates to conflict
- Workers and permission hooks no longer know which GUI to connect to
- GUI restarts become tied to the lifetime of worker execution

By separating the daemon, the GUI becomes a replaceable display/operation client.

### 3.3 State management should not be delegated to the manager agent

The manager's role is to interpret natural-language requests and turn them into tasks and coordination. Delegating processing that requires correctness—such as the worker limit, uniqueness of permission answers, schedules, and restart reconciliation—to an LLM reduces reproducibility and safety.

In Ryugu, judgment and wording are handled by the manager, while state transitions and constraint enforcement are handled by the daemon, which is deterministic code.

### 3.4 Running the daemon inside a Rex session does not eliminate the daemon

It is possible to start `ryugu-daemon` as a process inside a Rex session. But that only changes where it is placed; the daemon's responsibilities themselves remain.

Likewise, even if the manager is made an interactive agent inside a Rex session, a mechanism to hold the queue, Inbox, schedules, and audit history is still needed separately.

## 4. Behavior on failure

### 4.1 When the GUI is closed

The daemon, Rex server, and workers continue to run as separate processes. Reopening the GUI displays the daemon's current state.

However, logging out of the OS or stopping the systemd user service is a different matter. The bundled `ryugu-daemon.service` does not enable linger, so continuation after logout depends on the user manager settings. The lifetime of Rex and the workers also depends on how they are started and on the scope of service management.

### 4.2 When `ryugu-daemon` is stopped

Workers and terminals on Rex may themselves remain. But the following stop:

- New requests to the manager
- New dispatches from the queue
- Answers to Inbox cards
- Schedule execution
- State retrieval and operations from the GUI/CLI

On daemon restart, attempts whose exit cannot be confirmed are held as unknown, and new dispatches are stopped until reconciliation is complete. This is fail-safe behavior to avoid starting the same work twice.

In addition, unanswered Inbox cards tied to an unknown attempt become expired and their revision is updated. Therefore, reconnecting the GUI to the same daemon can carry over unanswered cards, but unanswered cards are not necessarily carried over as-is across a daemon restart.

### 4.3 When the Rex server is unreachable

Task history and Inbox history on the daemon side remain. Access to Rex is temporarily lost, and continuation/restoration of sessions and processes depends on how Rex stops and recovers. Ryugu reconciles the observations and treats work that cannot be confirmed as unknown or similar.

Being connected to the daemon and being able to reach the Rex host are displayed as separate states.

### 4.4 When the desktop PC is asleep or powered off

The daemon, manager, local workers, and local Rex server cannot be used. The laptop GUI cannot connect either.

This is acceptable. It is enough for the GUI to make clear that it is "connected to Remote: Desktop but currently disconnected"; no automatic failover or state synchronization is performed. If the user wants to continue working on the laptop side, they explicitly switch to Local. Local is the separate state of the laptop-side daemon; the desktop-side state does not move over.

Before offering this as a supported feature, confirm the host sleep settings, whether continuation after logout is needed, automatic startup of the daemon/Rex, and recovery after restart. Placement on an always-on server is a future option if the need arises.

Schedule times are, in principle, based on the daemon host's time zone.

## 5. Operator-device switching policy

"Migration" here does not mean moving state to the laptop. Only the working screen moves to the laptop, and the source of truth for state remains on the desktop.

### 5.1 Recommended architecture

```text
Laptop (trusted operator device)
  ryugu-app
    ├─ ConnectionProfile (connection target / credential reference)
    ├─ ConnectionSupervisor (SSH child process / connection monitoring)
    ├─ DaemonClient (deadline-bound IPC / asynchronous processing / operation IDs)
    └─ GUI state (snapshot freshness / selection state / operation results)
            │ private Unix socket
            ▼
       SSH local forwarding
            │ encrypted path / SSH host key verification
            ▼
Desktop PC (control foundation)
  sshd → ryugu-daemon ── SQLite (single source of truth for state)
             ├─ manager turn processing
             ├─ scheduler / Inbox / operations
             └─ Rex adapter → Rex server → workers / sidecars

Separate path (optional): laptop Rex client → Rex server (handoff)
```

The component names above are a proposal showing the division of responsibilities; they do not require independent Cargo crates or new processes. Extracting them as modules within the current `ryugu-app` is sufficient.

All that is needed on the laptop side is the Ryugu GUI and an environment that can connect to the desktop via SSH. The manager conversation, Inbox, queue, and worker state are obtained from the daemon, so no copying or synchronization is needed.

Opening the GUI simultaneously on the desktop and the laptop is also conceivable. However, the exclusion that can be confirmed in the current implementation is mainly the revision matching for Inbox answers. For manager sends, other mutating operations, terminal input, and diff comments, additional measures premised on concurrent use and lost responses are needed.

### 5.2 Displaying connection state

Do not implement elaborate automatic recovery or failover. Instead, make it always clear where the GUI is currently connected, whether the display is fresh, and whether mutating operations are possible.

Always display at least the following in the status bar or similar:

```text
⌂ Local ● Connected · updated 19:52:10
🖥 Remote: Desktop ● Connected · updated 19:52:10
🖥 Remote: Desktop ○ Disconnected · last updated 19:48:03
```

When disconnected, make clear that the snapshot is old and disable mutating operations. In principle, the following two operations are sufficient:

- `Reconnect`: reconnect to the same Remote profile
- `Switch to Local`: explicitly switch to the laptop-side daemon

When switching to Local, reset the display state and allow operations only after obtaining a new snapshot. Local and Remote are the separate states of separate daemons and are not automatically synchronized. Even when carrying unsent drafts between connection targets, make clear that the destination changes.

Do not indicate state by color alone; also show `Local`/`Remote: Desktop`, `Connected`/`Disconnected`, and the last update time in text.

Do not increase the layout vertically. Do not add a new banner, pane, or row for the connection display; keep it within one line of the existing status bar. Ensure that height and the positions of the main panes do not move when the state changes, and place `Reconnect`/`Switch to Local` when disconnected small at the right side of the same line. Show the detailed reason for disconnection in a tooltip or popover, and in narrow windows omit the reason first, prioritizing the connection target, state, and last update time.

### 5.3 What this approach carries over

- The manager conversation stored in the daemon
- Unanswered Inbox cards (those not expired by a daemon restart)
- The task queue and priorities
- The worker list and current state
- Schedules
- Continuation tasks created from submitted diff comments
- Audit history and alerts held in the DB

However, the manager conversation returned by a snapshot is the most recent 100 entries, and the input at manager execution time is the most recent 50 entries. History being stored in the DB and being able to browse the full history in the GUI are different things. For audit history as well, distinguish DB retention from providing a dedicated browsing UI.

Worker terminal screens are checked via capture through the daemon, or via handoff with a Rex client. Handoff is a separate path from the GUI connection, and using an external Rex client requires separate Rex connection settings.

### 5.4 What this approach does not carry over

- Window position and selection state of the desktop-side GUI
- Unsent manager input, unsent diff comments, and diff line selection
- The open tabs themselves
- Direct access to local files that exist only on the laptop side
- Connection while the desktop is asleep/powered off

To work with files on the laptop side, the laptop must be treated as a worker placement host, or the repository must also be prepared on the laptop side. This is a separate problem from GUI connection, and is excluded from Phase 1 of the remote GUI until the need is established.

## 6. Comparison with alternatives

### 6.1 Placing the manager itself in a Rex session

If the manager is run as a persistent session on the desktop-side Rex server, the same manager terminal can be reconnected to from a Rex client. It is also possible for the manager to use `ryugu-cli` to perform enqueue, status checks, and Inbox answers on the user's behalf.

However, this is a way to carry over the manager's terminal screen; it does not automatically carry over the Ryugu GUI's Inbox cards, queue, worker list, and diff comments.

In addition, holding both a GUI-side manager conversation and an in-Rex manager conversation makes it easy for the source of truth for the conversation to be duplicated.

In conclusion, this can serve as an auxiliary terminal path, but it is not the primary approach. For the time being, prioritize connection to the structured GUI.

### 6.2 Copying SQLite and the manager to the laptop

This could serve as an exceptional migration means when the desktop is stopped for a long period. But it is not adopted as the normal way to move.

The reasons are as follows:

- If state remains on both the desktop and the laptop, split-brain occurs
- It becomes ambiguous which daemon running workers return results and permission requests to
- Carrying over unconfirmed operations and unknown attempts is difficult
- Worktrees and Rex sessions remain on the desktop side, so moving only state does not move the actual work
- Credentials and the workers' return destination also become migration targets

### 6.3 A daemon on each machine with federated display

This is an approach in which each machine has a core, and the local core aggregates the state of other machines via SSH.

It is effective if independent manager state is also wanted on the laptop side and integrated display with the desktop side is desired. However, with the current use case it only adds complexity, and it is not adopted for the time being.

If it becomes necessary, reconsider it as a higher-level extension of the single-manager approach.

### 6.4 Exposing the daemon directly over TCP

Not adopted for the time being. Daemon connections are confined to SSH. Exposing it directly to the network would require Ryugu to newly take on management of authentication, encryption, and reachability scope.

## 7. Relationship to remote worker placement

Connecting the GUI from the laptop and running workers on another host are separate features.

In the current design, there is one manager and one daemon, and each worker can have a placement host.

```text
Desktop PC
  ryugu-daemon / manager / Inbox
    ├─ local worker
    └─ instructions via SSH / Rex
          ↓
Remote host
  Rex server
  remote worker
  worktree / sidecar
```

No manager or Ryugu daemon is placed on the remote side. However, for a remote worker to return permission requests and result reports, it must be able to reach the same Ryugu daemon through the configured socket. Placing a separate daemon on the remote side would split Inbox and manager state.

If the laptop only uses the GUI, SSH local forwarding from the laptop to the desktop is sufficient. On the other hand, if a worker on another host connects from the CLI/hook to the central daemon, a separate reachability path from the worker host to the center is needed. The configured socket on the remote side does not automatically become reachable.

If the single-manager approach is adopted, make forwarding that reaches the central daemon the only recommended procedure, and treat per-remote-host authentication, forwarding lifetime, and reconnection as a separate design. Existing E2E tests using fake SSH do not constitute real-machine verification of this part.

## 8. Implementation status and gaps

### 8.1 What currently works

- The GUI's connection-target socket can be replaced with `RYUGU_SOCKET`.
- The manager conversation, Inbox, queue, and worker state are in the daemon-side SQLite.
- Concurrent execution of manager processes is prevented by a daemon-side mutex.
- Inbox answers have revision matching and prevent double answers.
- While an unknown attempt exists, new dispatches are stopped.
- There is authentication by operator token.

Over SSH forwarding, the daemon's peer uid check is determined by the uid of the process connecting to the socket on the desktop side. The SSH remote-side connection process must have the same uid as the daemon, and this has not yet been verified on real hardware.

Therefore, the current assessment is "the conditions for it to work in implementation have been confirmed; real-machine connectivity is unverified."

### 8.2 Gaps to resolve before offering this as a supported feature

#### P0-1. IPC is synchronous

The current GUI executes connection, sending, and receiving synchronously on the GTK main thread. Not only snapshots, but also capture tabs and diff retrieval are synchronous. If multiple RPCs are delayed in sequence, the screen may freeze beyond the 5-second read timeout. Including connection/write waits and partial reception, no overall deadline is defined.

Include IPC asynchronization in Phase 1, not Phase 2. Place the IPC client outside GTK and return results to the main thread. Define an overall deadline including connection, sending, and receiving, and a write deadline, and make snapshots single-flight. Update capture centered on the selected tab, and make diff retrieval manual. Consider a separate queue or limited concurrent execution so that delays in read operations do not block mutating operations.

Also set deadlines and output size limits on daemon-side Rex/SSH/Git calls. Do not consider Phase 1 complete merely by shortening timeouts.

#### P0-2. Disconnection, freshness, and operability are not separated

In the current UI, even if snapshot retrieval fails, the old display and buttons remain. If the snapshot after reconnection is the same as before, the connection display may not recover. Individual capture and diff failures are also not sufficiently distinguished from daemon connection disconnection.

Manage the following as independent states:

- Transport connection state
- The time and freshness of the last authenticated snapshot obtained
- Success/failure of individual RPCs
- Operation result pending/confirmed/rejected/unknown

Always display the connection target, last retrieval time, and reason for disconnection, and allow mutating operations only after obtaining a new snapshot on reconnection. Stop all mutating paths with a common guard, including Enter sends, open popovers, diff comments, terminal input, adopt, sidecar start/stop, and rename.

Provide a connection generation ID and discard responses that return late from a previous connection. Do not create a new send queue while offline. However, unsent drafts may be retained.

What is disabled while disconnected is operations that change server state. Viewing the cache, selection, copying, reconnection, and settings operations may be allowed.

#### P0-3. Double execution on lost responses is not prevented

The GUI's request ID is currently fixed per process and is not used for general deduplication. Manager sends and diff comments have no mechanism to treat a retry after a lost response as the same operation.

For example, if SSH disconnects immediately after the daemon accepts a manager send, processing may continue on the server side even though an error is returned to the GUI. If the user resends the same content, it may be executed as a separate request. Inbox revision matching does not solve this problem in general.

Distinguish the communication request ID (unique for each RPC) from the logical operation idempotency key (reused when retrying the same operation).

| Operation | Handling on reconnection/retry |
|---|---|
| snapshot / capture / diff | Can be retrieved as a new request. Discard old responses |
| answer_inbox | Maintain existing exclusion with request ID + expected_revision. Add inquiry of the answer result, and re-retrieve on lost response |
| reception_send / comment_worker | Attach a client-generated operation ID, and handle message/task creation and deduplication in the same transaction in the DB |
| State settings such as rename | Adopt target revision or conditional update where possible |
| Sidecar start/stop, adopt, terminal input | If the result is unknown, do not resend automatically. Resolve by reconciliation or human confirmation |
| mark_task_seen | Only raises the task's seen revision, so the GUI resends it once a fresh snapshot still shows the result unseen. The one exception to the rule below |

In the minimal Phase 1 configuration, at least prohibit automatic resending of all mutating RPCs, and prioritize deduplication for manager sends and comments. For unsupported operations, establish a confirmation procedure or exclude them from the supported scope.

#### P0-4. SSH forwarding lifecycle and connection-target authentication are not designed

`ExitOnForwardFailure=yes` alone does not guarantee that Ryugu exists at the default remote socket, that the token is correct, or that the connection is maintained. `SO_PEERCRED` checks the uid of the process connecting to the socket at the SSH destination; it does not identify the user or GUI on the laptop.

Include the following in the design:

- Limit the SSH destination to a Host alias or connection target trusted by the user, and verify the known host key. Do not automatically accept a mismatched or unregistered key.
- Delegate initial SSH authentication setup to existing ssh settings, ssh-agent, and the like. Ensure background connections do not keep waiting for interactive input.
- Start `ssh` with an argument array, not shell string concatenation. Validate the Host name and socket path, and reject input that would be interpreted as arbitrary options.
- Create the local socket inside a user-only runtime directory (0700). Manage socket access rights, ownership, leftover files, multiple instances, and overly long paths.
- Design connection monitoring, keepalive, connection deadline, exponential backoff (with cap and jitter), and stopping/reaping child processes. Do not retry authentication errors indefinitely.
- After starting the tunnel, confirm the response of authenticated IPC before treating it as Connected. Do not treat mere SSH process survival as Connected.
- Verify on real hardware the remote-side `sshd` stream-local forwarding permission, same uid, and access to the socket parent directory.

Add a lightweight `hello` that returns a daemon instance ID or DB identifier and the corresponding protocol, and do not enable operations if connected to an unexpected different daemon. Even if substituting existing snapshot diagnostic information, define the meaning of the identifier.

#### P0-5. The operator token is an administrator-equivalent credential

The current operator role can be used not only for snapshots, but also for Inbox answers, terminal input, sidecar operations, task management, and the like. The token is not merely a view-only connection key. Combined with SSH same-user privileges, the laptop is treated as a trusted device that can operate the desktop.

The policy of placing the token initially with `scp` or similar is acceptable under the premise of a single user and trusted device. But state the following explicitly:

- Make the profile credential directory 0700 and the token 0600, and check ownership.
- Do not include the plaintext token in profile JSON, CLI arguments, logs, error messages, or child process environments.
- Treat existing environment-variable reading as compatibility support, and use an explicit token file in the product GUI.
- If the laptop is lost, disable the SSH key, reissue the token as needed, restart the daemon, and update all clients.
- Because the token hash is loaded at daemon startup, merely rewriting the token file does not change authentication while it is running.
- With the current single token, per-device revocation and actor identification are not possible.

A token rotation feature in the GUI can wait until Phase 2, but a procedure to stop access when a device is lost is needed in Phase 1. If there are SSH shell privileges as the same OS user, the token does not provide strong isolation from that OS user.

#### P0-6. Manager serialization and request uniqueness are not distinguished

`reception_lock` prevents concurrent execution of manager processes, but does not guarantee acceptance order, one send one turn, or recovery of unprocessed requests after restart. Multiple requests sent almost simultaneously could be processed redundantly by the earlier manager and the later manager.

In Phase 1, provide a single manager processing queue and manage message ID, turn ID, processing target range, and state (queued/running/completed/failed/unknown). Make acceptance of the user message and turn generation consistent, and explicitly indicate in the prompt which request is to be processed this time. For a running turn at restart, do not automatically re-execute all actions; check the result.

As a smaller interim measure, an operation in which the daemon atomically rejects the next `reception_send` while an unprocessed turn exists is also viable. However, this is conditional on not depending solely on the GUI busy display and on handling the same operation ID when a response is lost.

### 8.3 Other important items

#### P1-1. Pin the target of operations on old terminals/diffs

Terminal input resolves the latest attempt from the task ID, so if a retry occurs while an old capture is displayed, the input destination may differ from the attempt that was displayed. Diff comments also do not verify consistency with the worktree or base diff at retrieval time.

For terminal input, specify the attempt ID, block ID, or backend handle generation, and reject it if it does not match the current valid target. For diffs, return a fingerprint or similar that includes uncommitted changes in addition to the attempt/base commit at retrieval time, and if the display turns out to be old, prompt for re-retrieval and re-selection.

If terminal input and diff comments are included in the supported scope, raise this item to P0-equivalent.

#### P1-2. Unify log retrieval through the daemon

The current GUI reads a local log file and displays its tail. When connected remotely, not only will it be missing, but if a file with the same name happens to exist, different content may be displayed. In addition, the conditions for log file existence differ between the process backend and the Rex backend.

Add `attempt_log_tail(attempt_id, max_bytes)` and perform operator authentication, matching of an attempt existing in the DB, allowed directory checks, byte limits, partial tail reading, and UTF-8 boundary handling. Do not let the client specify an arbitrary file path. Distinguish no log, permission error, and disconnection, and also separate the meanings of Rex capture and log files. If remote worker logs are unsupported, state so explicitly.

#### P1-3. Limit profile switching

Phase 1 handles only one connection at a time. Choose Local/Remote at startup, and make `Reconnect` or `Switch to Local` an explicit operation when disconnected. Do not display multiple connections simultaneously or switch automatically.

Hold each profile's socket and token in an explicit `ConnectionProfile`/`DaemonClient`, and do not rewrite global environment variables. When switching the connection target, reset all snapshots, selected IDs, tabs, and diff selection, and allow operations only after obtaining a new snapshot. If carrying over unsent input, make clear that the destination changes.

#### P1-4. Separate daemon reachability and Rex reachability

The GUI can use capture and send over SSH-forwarded IPC, but handoff via a Rex client is a separate connection. In the handoff display, distinguish "Rex on the daemon host" from "Rex on the remote worker host" and show the connection target information.

Allow and display the state in which the daemon is Connected but the Rex host is Unavailable.

#### P1-5. Manage IPC version, load, and response size

On the GUI side as well, verify that the response protocol version and request ID match, and set a maximum response size. Make snapshot polling single-flight, and limit IPC concurrency and backoff when disconnected. Consider read/write deadlines and a concurrent connection limit on the daemon side as well.

If snapshots and diffs exceed limits, provide an explicit error or paging. Consider event differential synchronization in Phase 2 or later, and do not switch entirely to a push model from the start.

## 9. Recommended implementation phases

### Phase 0: Connectivity spike

- Confirm authenticated snapshot retrieval using same-user SSH stream-local forwarding on a real desktop and laptop.
- Use `RYUGU_SOCKET` and appropriately protected token placement, and first confirm read operations.
- When trying with the existing GUI, avoid operating on an old UI and do not repeat write operations when the network disconnects.
- Record the behavior of SSH disconnection, recovery, daemon restart, and authentication mismatch.
- Confirm whether capture, handoff, and worker state can be obtained in a real Rex environment.

The completion condition is that connection is established on real hardware and authentication, socket path, ownership, SSH policy, and constraints on failure are clear.

### Phase 1A: Connection/IPC foundation (implemented in v0.15.0)

1. Extract `ConnectionProfile`/`DaemonClient`
2. SSH forwarding start/stop, private runtime socket, connection-target verification, authenticated handshake
3. IPC asynchronization, overall deadline, response verification, single-flight polling, concurrency limits
4. Constant display of `Local`/`Remote: <name>`, connection state, and last update time
5. Guard on mutating operations while disconnected/Stale, discarding old responses
6. Explicit `Reconnect` and `Switch to Local` operations
7. Document token storage and revocation procedures

Do not implement automatic failover, an offline send queue, or state synchronization between Local/Remote. The completion condition is that the GUI remains responsive during disconnection/delay, the connection target and staleness of the display are clear, state changes are not executed, and operations become possible only after reconnection and snapshot update.

### Phase 1B: Operation consistency and feature porting (implemented in v0.15.0)

6. Idempotency of manager sends and comments, serialization of manager turn acceptance and clarification of processing units
7. Unknown display and result inquiry when a write response is lost. Maintain existing Inbox revision matching
8. If providing terminal input and diff comments, add matching of the target attempt/block/diff. Prohibit blind resending of external operations such as sidecars
9. Log tail retrieval through the daemon, handoff labeling, display of individual Rex failures
10. Regression tests with the local GUI, real two-device tests, and preparation of operating procedures

The completion condition is passing acceptance tests including two devices, communication failures, and daemon restart, and documenting how unknown results are handled for officially supported operations.

### Phase 2: As needed

- Profile GUI editing, multiple connections/tab switching
- Per-device tokens, individual revocation, per-device audit
- Snapshot paging, differential synchronization, event subscription
- Procedure for moving daemon placement to an always-on host
- Automation of remote worker return-connection management

Federation, bidirectional SQLite synchronization, proprietary TCP exposure, and making the manager resident in Rex may remain out of scope.

## 10. GUI connection state display

Internal state may be managed in detail, but keep the UI display simple.

| UI display | Meaning | Mutating operations |
|---|---|---|
| `Connecting` | One of SSH forwarding, authentication, or initial snapshot retrieval is in progress | Not allowed |
| `Connected` | Connection target is confirmed and the snapshot is fresh | Allowed conditionally |
| `Stale` | There is a connection but snapshot update is failing, or the display is old | Not allowed |
| `Disconnected` | No tunnel, IPC unreachable, authentication failure, protocol mismatch | Not allowed |

The items always displayed are the connection target (`Local` or `Remote: Desktop`), the above state, and the last update time. Add the reason for disconnection briefly. Example: `Remote: Desktop ○ Disconnected · last updated 19:48:03 · SSH unreachable`.

Hold `last_successful_snapshot_at` and `connection_generation`. Even when Connected, if the relevant RPC is in-flight, suppress double submission of the same operation. Make operation results (pending/confirmed/rejected/unknown) a separate axis from connection state. Reconnecting does not automatically turn unknown into confirmed.

## 11. Connection profile example

```json
{
  "schema_version": 1,
  "name": "desktop",
  "display_name": "Desktop",
  "ssh_host": "ryugu-desktop",
  "remote_socket": "/run/user/1000/ryugu/ryugu.sock",
  "token_file": "credentials/desktop.token",
  "expected_daemon_id": null
}
```

Change the UID and paths according to the usage environment. A relative token path is resolved relative to the directory containing the profile file, and that directory must be 0700 and the token 0600. `expected_daemon_id` is matched in the `hello` handshake and can be checked with `ryugu-cli doctor`.

Use the same `DaemonClient` for local connections as well, changing only whether SSH forwarding is present. Phase 1 handles only one connection at a time, and Local/Remote switching is an explicit operation that resets display state.

## 12. Acceptance test plan

Use existing E2E tests as regression tests and add tests for the remote GUI. In particular, fault injection that cuts communication after a side effect is executed but before the response is received is needed. Separate fault injection with a fake IPC server/relay from E2E in a real SSH environment.

At a minimum, confirm the following:

- With normal SSH socket forwarding and token, an authenticated snapshot is obtained and the state becomes Connected
- With a wrong token, wrong uid, host key mismatch, or protocol mismatch, operations become impossible, with no automatic acceptance or infinite reconnection
- If SSH forwarding is alive but there is no daemon socket, the state does not become Connected
- Even if snapshot/capture/diff are delayed, GTK operations and rendering do not stop
- With multiple capture tabs and simultaneous use on two devices, polling and thread counts do not increase without limit
- Even if Enter, popover, terminal, diff, and Inbox operations are performed while disconnected, no mutating RPC is issued
- If the same Inbox is answered simultaneously from two devices, only one commits
- Even if responses to Inbox answers, manager sends, and comments are cut off, retrying the same operation does not execute it redundantly
- Even if manager sends are made almost simultaneously from two devices, they result in ordered acceptance or an explicit busy rejection, and the same request is not reprocessed unintentionally
- If the attempt changes before terminal input, input to the old target is rejected
- If the worktree changes after diff retrieval, commenting on the old diff prompts for re-retrieval/re-confirmation
- If communication is cut off immediately after an external operation, unknown is displayed and it is not blindly resent
- Even if the snapshot after reconnection is the same as before, the connection display and operability recover correctly
- Even if a response from an old connection arrives late, it does not overwrite the new screen
- After daemon restart, unknown/expired are reflected and answers to old cards are rejected
- If only Rex stops while the daemon is connected, daemon connection and Rex reachability are displayed distinctly
- Old credentials can be rejected by token revocation and SSH key disabling
- Recovery from leftover sockets, multiple instances, and abnormal termination is possible without deleting unrelated sockets
- With large logs, invalid attempt IDs, and no log, size limits, authentication, and error classification work
- Behavior on GUI exit, logout, sleep, and wake matches the documented service lifetime

## 13. Undecided items

The following are not yet established as operational requirements, and review recommendations are not treated as settled matters.

1. Whether workers need to run on local files or repositories on the laptop side.
2. How far to allow simultaneous writes from multiple GUIs.
3. How far to retain drafts while offline.
4. Whether SSH key disabling or token reissue, or both, is mandatory in the revocation procedure when a device is lost.

The following have been adopted as policy.

- Place the daemon as a control foundation separate from Rex.
- Connect only the GUI remotely; do not copy state.
- An auxiliary path placing the manager in a Rex session is unnecessary for the time being.
- The operator token may be placed manually only initially, under the premise of a single user and trusted device. However, safe placement and revocation procedures are mandatory.
- Disable server-state changes while disconnected. Allow viewing, copying, and local drafts.
- Remote may be unusable while the desktop is unavailable. Do not perform automatic failover or state synchronization; if needed, the user explicitly switches to Local.
- Always display the connection target, connection state, and last update time. Prioritize making the state clear over elaborate automatic recovery.

## 14. What not to do

- Copy SQLite to the laptop as the normal means of moving
- Hold separate manager state on the desktop and laptop and synchronize it later
- Expose the daemon directly over TCP
- Hold the source of truth for the manager conversation in multiple places: the GUI, Rex terminal, and daemon
- Confirm permission answers or task completion solely from Rex program status
- Automatically resend mutating RPCs when a response is lost (except
  `mark_task_seen`, see the table above)
- Judge Connected solely because the SSH process is alive

## Appendix A. Disposition of design review items

Design review items were incorporated as follows after checking them against the source code.

| Review item | Disposition | Reflected in |
|---|---|---|
| Move IPC asynchronization forward to Phase 1 | Adopted | §8.2 P0-1, §9 Phase 1A |
| Separate disconnection, freshness, and unknown operation results | Adopted | §8.2 P0-2, §10 |
| Prevent double execution on lost responses | Adopted | §8.2 P0-3 |
| SSH forwarding lifecycle and connection-target authentication | Adopted | §8.2 P0-4, §11 |
| Treat the operator token as administrator-equivalent | Adopted | §8.2 P0-5 |
| Distinguish manager serialization and request uniqueness | Adopted | §2.2, §8.2 P0-6 |
| Pin terminal/diff targets | Adopted. P0-equivalent if included in the provided scope | §8.3 P1-1 |
| Route log retrieval through the daemon and backend differences | Adopted | §8.3 P1-2 |
| Limit profile switching | Adopted | §8.3 P1-3, §11 |
| Separate daemon reachability and Rex reachability | Adopted | §4.3, §8.3 P1-4 |
| Distinguish Inbox expiry after restart and answer consumption | Adopted | §2.2, §4.2 |
| Make logout/sleep/power-off operational conditions | Adopted | §4.1, §4.4 |
| Separate the remote worker return path from GUI forwarding | Adopted | §7 |
| Manage IPC version, load, and response size | Adopted | §8.3 P1-5 |
| Make the scope of carried-over state accurate | Adopted | §2.3, §5.2, §5.3 |
| Weaken assertions about Rex failures | Adopted | §4.3 |
| Remove the current state of the Linux Rex GUI from the basis | Adopted | §6.1 |
| Reorganize into Phase 0/1A/1B/2 | Adopted | §9 |
| Acceptance test plan | Adopted | §12 |
| Whether desktop OFF is acceptable | Acceptable. Addressed by state display and explicit Local switching | §4.4, §5.2, §13 |
| Whether laptop-side workers are needed | Kept as undecided | §13 |

Maintain the core review policy of "single daemon + remote GUI via SSH," and Phase 1A/1B was implemented in v0.15.0. Real-machine Phase 0 verification remains for the decision to offer this as a supported feature.
