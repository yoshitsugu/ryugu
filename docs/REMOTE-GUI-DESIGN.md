# Ryugu Remote GUI (Desktop to Laptop) Design Notes

These are design notes for the remote GUI. See
`docs/DAEMON-AND-LAPTOP-MIGRATION.md` for the detailed rationale,
alternatives, acceptance tests, and review decisions.

## Adopted approach

- Keep the manager, `ryugu-daemon`, and SQLite on the desktop PC.
- On the laptop, run only the Ryugu GUI and connect to the desktop daemon
  through an SSH-forwarded Unix socket.
- This is not a state migration; it is a switch of the operating terminal.
- Use Rex for worker sessions, sidecars, and terminal handoff.
- Do not make putting the manager itself in a Rex session the primary
  approach. It can move the conversation terminal, but it cannot preserve
  structured state such as Inbox cards and makes it easy to duplicate the
  source of truth for the conversation.
- Reconsider a federated approach in which each machine has its own core
  only if independent manager state is needed on the laptop as well.
- Do not use copying SQLite for normal movement, and do not expose the
  daemon directly over TCP.
- Remote may be unavailable while the desktop is unavailable.
  Do not perform automatic failover or state synchronization between Local
  and Remote.
- Prioritize always showing the connection target, connection state, and
  last update time over elaborate automatic recovery. When disconnected,
  make `Reconnect` and `Switch to Local` explicit operations.

Phase 1A/1B was implemented in v0.15.0. It includes connection profiles,
SSH Unix socket forwarding, asynchronous IPC, connection-state display,
mutation guards while disconnected or Stale, idempotency for manager sends
and diff comments, manager turn management, terminal/diff target pinning,
and log retrieval through the daemon. However, Phase 0 connectivity has not
yet been verified with a real desktop/laptop, real SSH, and real Rex. Do
not treat passing automated tests with fake SSH forwarding and fake Rex as
hardware verification.

## Phase 0: Connectivity spike

- Verify authenticated snapshot retrieval using same-user SSH stream-local
  forwarding on an actual desktop and laptop.
- Verify read-only operations first, and do not repeat write operations
  when disconnected.
- Record behavior for SSH disconnection, recovery, daemon restart, and
  authentication mismatch.
- Verify that capture, handoff, and worker state can be obtained in a real
  Rex environment.

## Phase 1A: Connection and IPC foundation (implemented in v0.15.0)

- Extract `ConnectionProfile` / `DaemonClient`.
  Phase 1 handles only one connection at a time, and switching between
  Local and Remote is an explicit operation that resets display state.
- The GUI starts and monitors SSH forwarding as a child process.
  Validate the SSH destination and socket path, and start it with an
  argument array. Create the local socket in a user-only runtime directory
  (0700).
- Verify the SSH host key, and do not automatically accept a mismatched or
  unregistered key. Do not retry authentication errors indefinitely.
- After starting the tunnel, mark the connection Connected only after
  verifying an authenticated IPC response and the destination daemon. Do
  not treat a live SSH process alone as Connected.
- Make IPC asynchronous, and add an overall deadline covering connection,
  sending, and receiving; a write deadline; response protocol version and
  request ID validation; a maximum response size; single-flight polling;
  and a concurrency limit.
- Always display the connection target, connection state, and last update
  time in the UI. Example:
  `🖥 Remote: Desktop ○ Disconnected · last updated 19:48:03`.
  Do not represent state by color alone.
- Do not add a new banner, pane, or row for connection display.
  Keep it within one line of the existing status bar, and do not let state
  changes move its height or the position of major panes. Show detailed
  disconnection reasons in a tooltip or popover.
- Manage connection state, snapshot freshness, individual RPC failures, and
  unknown operation results separately. While disconnected or Stale, use a
  common guard to stop operations that change server state. Viewing,
  copying, and local drafts may be allowed.
- In principle, allow only `Reconnect` and `Switch to Local` while
  disconnected. Local is separate state in a separate daemon and is not
  synchronized automatically.
- Treat the operator token as an administrator-equivalent credential.
  Use mode 0700 for the credential directory and 0600 for the token, and
  provide a revocation procedure for loss.

## Phase 1B: Operation consistency and feature porting (implemented in v0.15.0)

- Add operation-ID-based idempotency to manager sends and diff comments.
- Manage manager turn acceptance order and processing units, and prevent
  reprocessing the same request.
- When a write response is lost, display unknown and resolve it by querying
  the result. Prohibit automatic resending of mutating RPCs.
  The one exception is `mark_task_seen`: it only raises a task's seen
  revision, so the GUI sends it again after a lost response, once a fresh
  snapshot still shows the result unseen. Seen state lives in the daemon,
  so a result viewed on the laptop is also seen on the desktop.
- Preserve the existing Inbox revision check and allow answer results to be
  retrieved again.
- When providing terminal input and diff comments, verify the target
  attempt / block / diff, and reject operations against stale displays or
  require reconfirmation.
- Do not automatically resend external operations such as sidecar start/end,
  adopt, or terminal input when the result is unknown.
- Route log tails through daemon IPC
  `attempt_log_tail(attempt_id, max_bytes)` and prohibit arbitrary path
  specification. State the log availability conditions for the process and
  Rex backends and the supported scope of remote worker logs.
- In handoff display, distinguish Rex on the daemon host from Rex on a
  remote worker host, and display daemon reachability and Rex reachability
  as separate states.
- Run acceptance tests covering two terminals, communication failures, and
  daemon restart.

## Windows laptop

On a Windows terminal, the recommended approach is to display the Linux
Ryugu GUI running on WSL2 through WSLg and connect from within WSL to the
desktop over SSH. The current GTK4 GUI and Unix socket forwarding can be
used as-is. Put the profile and operator token in the WSL home directory,
not on the Windows side. See `docs/WSL2-WINDOWS.md` for the concrete
procedure.

Even if a native Windows client is built, keep the manager,
`ryugu-daemon`, SQLite, and workers on the desktop side and limit the
Windows side to a thin GUI client. With Ryugu's single-manager approach, an
equivalent core is not required on the laptop. Consider a Windows-side
daemon/core separately only if local workers are needed on the laptop.

Issues for native Windows support:

- The current `ryugu-client` depends on UnixStream, Unix permissions, and
  `/dev/urandom`. On Windows, abstract this to SSH local TCP forwarding
  (`127.0.0.1:<ephemeral>:/run/user/<uid>/ryugu/ryugu.sock`) or a connection
  helper over SSH stdio. First verifying TCP loopback forwarding on real
  hardware is the smaller step. Because other processes can also reach a
  local TCP port, retain loopback-only binding, a short-lived port,
  operator token authentication, and daemon_id verification.
- Put profiles and tokens under `%APPDATA%` / `%LOCALAPPDATA%`, and protect
  them with ACLs restricted to the current user instead of Unix modes.
- First spike a GTK4/libadwaita Windows build of the GUI and verify DLL
  bundling, Japanese IME, clipboard, fonts, and DPI scaling. If distribution
  or usability problems are significant, also consider a separate frontend
  using a cross-platform GUI framework. However, that would be a UI rewrite
  including text selection, input, and accessibility, so do not immediately
  replace the Linux version.

## Phase 2 (if needed)

- GUI editing of profiles, multiple connections, and tab switching.
- Per-terminal tokens, individual revocation, and per-terminal auditing.
- Snapshot paging, differential synchronization, and event subscriptions.
- A procedure for moving the daemon to an always-on host.
- Automated management of return connections for remote workers.

## Setup (v0.15.1)

Prerequisites:

- `ryugu-daemon` is running on the desktop side.
- The laptop can connect to the desktop using normal SSH public-key
  authentication.
- The SSH host key has already been verified through a normal SSH
  connection. Ryugu starts SSH with `StrictHostKeyChecking=yes` and does not
  automatically accept an unregistered or mismatched host key.
- The exact path of the desktop-side daemon socket is known.
  In a normal systemd user environment with `XDG_RUNTIME_DIR`, the default
  is `/run/user/<uid>/ryugu/ryugu.sock`; otherwise it is
  `~/.local/state/ryugu/ryugu.sock`. The daemon startup log also prints
  `listening on ...`.

Place the profile and token on the laptop side. Because the operator token
is an administrator-equivalent credential, use mode 0700 for the destination
directory and 0600 for the token. A relative `token_file` is resolved
relative to the directory containing the profile file.

```sh
mkdir -p ~/.config/ryugu/profiles
chmod 700 ~/.config/ryugu ~/.config/ryugu/profiles
scp desktop:~/.local/state/ryugu/operator.token \
  ~/.config/ryugu/profiles/desktop.token
chmod 600 ~/.config/ryugu/profiles/desktop.token
```

`~/.config/ryugu/profiles/desktop.json`:

```json
{
  "schema_version": 1,
  "name": "desktop",
  "display_name": "Desktop",
  "ssh_host": "ryugu-desktop",
  "remote_socket": "/run/user/1000/ryugu/ryugu.sock",
  "token_file": "desktop.token",
  "expected_daemon_id": null
}
```

Make `name` match the file name without its extension. `ssh_host` may be a
Host name from `~/.ssh/config`. After the first connection, run
`ryugu-cli --profile desktop doctor` on the desktop or laptop side and set
the displayed `daemon_id` as `expected_daemon_id` so that the handshake can
reject accidental connections to a different daemon.

Start:

```sh
ryugu-app --profile desktop
ryugu-cli --profile desktop status
```

The GUI starts SSH forwarding as a child process and becomes Connected after
an authenticated `hello` and snapshot retrieval. It displays the connection
target, state, and last update time within one line of the existing status
bar. When disconnected, make `Reconnect` and `⌂ Local` explicit operations,
and do not perform automatic failover or state synchronization between Local
and Remote.

## Token revocation and rotation

If the laptop is lost or a similar event occurs, both disable the SSH key
and reissue the operator token.

1. Disable the SSH public key on the desktop side (for example, remove it
   from `authorized_keys`).
2. Stop the daemon.
3. Delete the desktop-side `~/.local/state/ryugu/operator.token`, or replace
   it with a new random value and set mode 0600. If deleted, it is generated
   anew on the next startup.
4. Restart the daemon. Attempts that were running may become unknown, so
   check INBOX and unknown states after restart.
5. Redistribute the new token to trusted terminals. The old token cannot be
   used for authentication after restart.

The current token is shared across terminals; per-terminal individual
revocation is Phase 2.

## Known limitations and unverified items

- Phase 0 verification with a real desktop/laptop, real SSH, and real Rex
  is not complete.
- Remote cannot be used while sleep, power-off, or logout on the desktop
  stops the daemon or Rex. Linger and power management are settings in the
  user's environment.
- Only one connection is handled at a time. Profile GUI editing, multiple
  connections, per-terminal tokens, and differential synchronization are
  Phase 2.
- Manager sends and diff comments are made idempotent with operation IDs.
  When responses to Inbox answers, terminal input, sidecar operations,
  adopt, or similar operations are lost, do not resend automatically;
  refresh and check the state.
- A manager turn that was running at restart is retained as `unknown` and is
  not replayed automatically because it may have partially executed.
- `RYUGU_SSH_PROGRAM` is an environment variable for replacing the SSH
  executable for testing and diagnostics. Do not set it during normal
  operation.
