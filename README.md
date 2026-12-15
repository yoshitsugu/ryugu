# Ryugu

[![CI](https://github.com/yoshitsugu/ryugu/actions/workflows/ci.yml/badge.svg)](https://github.com/yoshitsugu/ryugu/actions/workflows/ci.yml)

Ryugu (竜宮) is a Linux desktop app for running several coding agents
without losing track of them. A manager receives requests, assigns them to
workers within a concurrency limit, and collects permission requests and
questions in one inbox.

![Ryugu UI](docs/ui.png)

> **Status:** experimental. The core workflow is implemented, but some
> integrations still need verification on real hardware.

## What it does

- Queues requests and limits how many workers run at once
- Keeps follow-up requests with the same worker, session, and worktree
- Shows permission requests and questions as structured inbox cards
- Marks results you have not looked at, and sends desktop notifications for
  what needs you while the window is in the background
- Displays worker diffs and sends line-level review comments back to the
  worker
- Supports schedules, sidecar terminals, session adoption, and handoff
- Can place workers on remote hosts and connect a laptop GUI to a desktop
  daemon over SSH

## Today view

Open **今日** to see which request needs attention first. The view uses
the current space snapshot and saved explanations. Opening cards and
comparing alternatives do not send requests to the model.

Use **Alt+1** through **Alt+4** for Today, work status, reviews and handoff.
**Alt+5** opens worker management, queues, the inbox and schedules.
**Alt+↑** and **Alt+↓** move between items. In a question, **A** to **D**
focus a choice and Enter sends it; permission requests have no such key.
Failed tasks stay in Today until you retry or dismiss them.
Use **あとで** to defer a question, a decision or a personal TODO. Times are
shown in your local time zone. A deferred TODO returns to the list without
a notification. Deferring a question does not free its worker slot.
Open **元の依頼** on a question or review to check the task brief when available.
**Alt+M** focuses the manager. Drag the left edge of the chat to resize it.
The divider also accepts Left, Right and Home (reset).

Click a running worker in the sidebar to open its terminal in the details
area. Click the terminal output or the input field to focus it. When the
field is empty, arrow keys, Enter and Esc go to the running worker. While
editing a message or composing with an IME, the field keeps those keys.
Press Enter after typing to submit the message. The on-screen buttons
also send one key each to the displayed attempt. Ryugu never answers a
trust prompt automatically. Older local daemons without key support can
use the local Rex CLI when the live block is uniquely identified.
Use **概要へ戻る** to return to the task without closing its terminal. See the [daily workflow guide](docs/DAILY-WORKFLOW-PLAN.md).

## Quick start

Requirements: Rust 1.100.1 or later, GTK 4.12 or later, and libadwaita 1.5 or
later.

```bash
cargo build --workspace
./target/debug/ryugu-daemon --allowed-root ~/src &
./target/debug/ryugu-app
```

The default manager and workers are simulations, so this starts without an
external agent. State is stored in `~/.local/state/ryugu`.

Send a request from the GUI, or use the CLI:

```bash
./target/debug/ryugu-cli chat --text "Add tests for authentication"
./target/debug/ryugu-cli status
```

By default the worker limit follows this machine's memory: one worker per
3 GiB after reserving 4 GiB, at most 8 and at most the CPU count, but never
below 2. To choose a number yourself, run `ryugu-cli limit --n 4`;
`ryugu-cli limit --n auto` returns to the automatic value. A space can
also hold its own tasks to fewer, so other spaces get the rest:
`ryugu-cli space-set --space work --cap 1`.

## Use Claude Code for real requests

The demo queues each ordinary message immediately and writes a sample
file on approval. It cannot answer questions. To enable inference and
real work, set both commands in `~/.config/ryugu/config.json` on the daemon
host and restart the daemon.

```json
{
  "manager_cmd": ["ryugu-cli", "claude-manager"],
  "worker_cmd": ["ryugu-cli", "claude-worker"]
}
```

Ensure the daemon can find the updated `ryugu-cli` and authenticated
`claude` on PATH. The installer supplies
[`~/.config/ryugu/claude-settings.json`](packaging/claude/claude-settings.json)
for Inbox permission prompts. Install it manually for a source build.
The manager sends conversation and task context to Claude. Workers may
send file contents, so review permissions before granting access.

For new reports, the built-in Claude manager makes one additional background
call when a summary exceeds 240 characters, has at least three nonempty lines,
or mentions multiple `PR #` references. It sends the title, summary and open
issues to Claude, with tools disabled. The daily view shows the main point,
up to three actions and context alongside an expandable original. This
best-effort step skips inputs over 16 KiB and may be dropped on restart or
overload. The original report remains available even if summarization fails.
Summaries cannot approve work or enqueue tasks.

After completion, use **同じワーカーに続きを頼む** in the work or review view
to submit a continuation to that worker. **質問だけする** in the same dialog
asks the worker to answer without changing anything. Ryugu records the follow-up as
a task and resumes the session when available. Process workers expose a
read-only log instead of a terminal.

With the Rex backend (`"backend": "rex"`), a worker can instead run Claude
Code interactively in its Rex block, so its terminal can be followed from
DETAIL: `"worker_cmd": ["ryugu-cli", "claude-worker", "--interactive"]`.
Approvals and results still go through Ryugu. Claude Code may first ask
whether to trust a new repository; Ryugu never answers that screen and
reports a worker that has not started after a minute. See
[Rex integration](docs/REX-INTEGRATION.md#implemented-interactive-claude-code-workers).

Interactive mode is opt-in. To let the manager choose it per task while
print mode stays the default, name both commands in `worker_cmds`:

```json
{
  "backend": "rex",
  "manager_cmd": ["ryugu-cli", "claude-manager"],
  "worker_cmd": ["ryugu-cli", "claude-worker"],
  "worker_cmds": {
    "claude": ["ryugu-cli", "claude-worker"],
    "claude-interactive": ["ryugu-cli", "claude-worker", "--interactive"]
  }
}
```

The manager picks the interactive command only for work the user will
intervene in midway or wants to follow in the terminal; code changes,
investigation, review and unattended work stay on the default.

## Connect to another manager

Each daemon has one manager. Add a connection profile per daemon and
switch using the GUI connection menu. Follow the
[SSH and token setup](docs/WSL2-WINDOWS.md#6-place-the-operator-token-and-connection-profile)
on the client. Copy [the profile template](packaging/profile.example.json)
to `~/.config/ryugu/profiles/desktop.json` and adjust the SSH host and
remote socket. Keep the matching operator token private (mode 0600).

```bash
ryugu-cli --profile desktop status
ryugu-app --profile desktop
```

## How it works

```text
GUI / CLI ── Unix socket ── ryugu-daemon ── workers
                                  │
                                  └── SQLite
```

- `ryugu-daemon` owns the queue, worker limit, inbox, schedules, and
  history.
- `ryugu-app` is the GTK4/libadwaita interface.
- `ryugu-cli` provides operator and worker commands.
- `ryugu-core` contains the state machine and validated domain types.
- `ryugu-client` handles local and SSH-forwarded daemon connections.
- `rex-adapter` abstracts local-process and Rex worker backends.

When a Git repository is specified, each worker gets a dedicated worktree
and branch. Follow-up tasks reuse them. Worktrees are never deleted
automatically.

## Safety model

- External operations are recorded before execution.
- Unknown outcomes are not retried automatically.
- Permission cards accept only one answer.
- Worker capabilities are scoped to one attempt and stored hashed.
- Repository access can be restricted with `--allowed-root`. A `repo_path` on
  a remote host must be under that host's `rex_hosts[].allowed_roots`; a host
  without them accepts no `repo_path`. A config file with unknown keys or
  wrong types stops the daemon instead of being ignored.
- The manager agent can run commands only by name: worker commands from
  `worker_cmds` and sidecars from `sidecar_cmds` in the config file.
  Arbitrary commands need the operator (GUI or `ryugu-cli`). A preset such
  as `cargo test` still runs code in the worker's worktree, and the manager
  can start it without a permission card, so add presets with that in mind.
- Remote GUI access uses SSH-forwarded Unix sockets, not a public TCP port.

Ryugu assumes a trusted local user and repository. It does not provide
strong isolation between processes running under the same UID. Workers run
as your user, so a worker that reads `operator.token` in the state directory
can do anything the operator can, including answering its own permission
cards. The bundled `claude-settings.json` denies Claude Code reads of the
token and database files under the default state directory, but that does
not stop shell commands. `install.sh` does not overwrite an existing
`~/.config/ryugu/claude-settings.json`; copy its `permissions` block by hand
when upgrading. Treat permission cards as a check on a cooperative worker,
not as a sandbox.

## Documentation

- [Usage flows](docs/USAGE-FLOWS.md)
- [Manager design](docs/MANAGER.md)
- [Domain model](docs/DOMAIN-MODEL.md)
- [Rex integration](docs/REX-INTEGRATION.md)
- [Remote GUI design](docs/REMOTE-GUI-DESIGN.md)
- [Windows and WSL2 setup](docs/WSL2-WINDOWS.md)
- [UI design rules](docs/UI-DESIGN-RULES.md)

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
scripts/full-verification.sh
scripts/cargo-deny-check.sh
```

## Known limitations

- Terminal tabs use captured output, not a full embedded PTY.
- Voice input is not implemented.
- Remote GUI and some Rex integrations still need real-hardware
  verification.
- Distribution packaging is currently a tarball plus `install.sh`.

## License

Apache License 2.0. See [LICENSE](LICENSE).
