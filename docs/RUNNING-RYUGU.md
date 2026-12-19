# Running Ryugu

[First run](../README.md#try-the-demo) · [Claude Code](#use-claude-code-for-real-requests) · [Interactive terminals](#interactive-terminals) · [Remote Chief](#connect-to-another-chief) · [Worker limits](#worker-limits) · [Safety](#safety-model)

## Use Claude Code for real requests

**Use trusted repositories.** Workers run as your user. Chief sends
conversation and task context to Claude, and workers may send file contents.
Read the [safety model](#safety-model) before granting access.

On the daemon host, sign in to Claude Code. Make sure the daemon can find
both `claude` and `ryugu-cli` on its PATH. For a source build, run these
commands from the repository root in the shell that will start the daemon.

```bash
export PATH="$PWD/target/debug:$PATH"
mkdir -p ~/.config/ryugu
cp -n packaging/claude/claude-settings.json ~/.config/ryugu/claude-settings.json
```

The installer already supplies [the permission settings](../packaging/claude/claude-settings.json).
If you have an existing file, compare the permission rules and the
`PermissionRequest` hook. The copy command preserves your existing file.

Merge these two entries into `~/.config/ryugu/config.json`.

```json
{
  "manager_cmd": ["ryugu-cli", "claude-manager"],
  "worker_cmd": ["ryugu-cli", "claude-worker"]
}
```

Restart the daemon to apply the settings. If you started the demo in
a foreground terminal, stop it with Ctrl+C first. From the repository root,
start it again with `./target/debug/ryugu-daemon --allowed-root "$HOME/src"`.
In another terminal, run `./target/debug/ryugu-cli doctor` to check the
connection, worker command and Claude settings.

### What gets sent for report summaries

For new reports, Chief running on Claude Code makes one additional background
call when a summary exceeds 240 characters, has at least three nonempty lines,
or mentions multiple `PR #` references. It sends the title, summary and open
issues to Claude, with tools disabled. The daily view shows the main point,
up to three actions and context alongside an expandable original. This
best-effort step skips inputs over 16 KiB and may be dropped on restart or
overload. The original report remains available even if summarization fails.
Summaries cannot approve work or enqueue tasks.

## Worker conversations

Ryugu reads a Claude Code worker's conversation from the transcript that
Claude Code keeps for the worker's session on the host where the worker
runs: `$CLAUDE_CONFIG_DIR/projects/*/<session-id>.jsonl`, or under
`~/.claude` without that variable, as set for the daemon on this machine and
for the SSH login on a remote host. Remote transcripts are read over SSH.
A local Rex worker runs in the Rex server's environment, so give the Rex
server and the daemon the same `HOME` and `CLAUDE_CONFIG_DIR`.
Print and interactive workers both have one; simulated, Codex and adopted
workers do not. Claude Code deletes transcripts after 30 days by default
(`cleanupPeriodDays`), and its transcript format can change between
releases, so entries Ryugu does not recognize are skipped.

```bash
ryugu-cli transcript --worker WORKER_ID [--follow] [--json]
```

A view that follows a transcript, such as `--follow`, notices that the file
was replaced only when the new file is shorter than what was already read;
the view then shows the new file's end. A replacement that has already grown past that
point is read on from the same byte offset.

With `--json`, the worker's history lists its newest 200 tasks and 500
requests, with summaries cut at 1,000 characters and at most 3 MiB of JSON in
all; `tasks_omitted` and `requests_omitted` count any older ones left out.

Tool output in a transcript can contain secrets. Only the operator reads it,
and it is not sent to Chief.

## Interactive terminals

To make every Claude Code worker interactive, set `"backend": "rex"` and
`"worker_cmd": ["ryugu-cli", "claude-worker", "--interactive"]` in the daemon
config. Approvals and results still go through Ryugu. If Claude Code asks
whether to trust a repository, review the prompt in the terminal yourself.
Ryugu reports a worker that has not started after a minute. See
[Rex integration](REX-INTEGRATION.md#implemented-interactive-claude-code-workers).

To keep print mode as the default and let Chief choose interactive
mode per task, configure both commands in `worker_cmds`.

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

Chief picks the interactive command only for work the user will
intervene in midway or wants to follow in the terminal. Code changes,
investigation, review and unattended work stay on the default.

Click a running worker in the sidebar to open its terminal in the details
area. Click the terminal output or the input field to focus it. When the
field is empty, arrow keys, Enter and Esc go to the running worker. While
editing a message or composing with an IME, the field keeps those keys.
Press Enter after typing to submit the message. The on-screen buttons
also send one key each to the displayed attempt. Ryugu never answers a
trust prompt automatically. Older local daemons without key support can
use the local Rex CLI when the live block is uniquely identified.
Use **Back to overview** to return to the task without closing its terminal.

<a id="connect-to-another-manager"></a>

## Connect to another Chief

Each daemon has one Chief. Add a connection profile per daemon and
switch using the GUI connection menu. Follow the
[SSH and token setup](WSL2-WINDOWS.md#6-place-the-operator-token-and-connection-profile)
on the client. Copy [the profile template](../packaging/profile.example.json)
to `~/.config/ryugu/profiles/desktop.json` and adjust the SSH host and
remote socket. Keep the matching operator token private (mode 0600).

```bash
ryugu-cli --profile desktop status
ryugu-app --profile desktop
```

## Worker limits

By default the worker limit follows this machine's memory. It allows one worker per
3 GiB after reserving 4 GiB, at most 8 and at most the CPU count, but never
below 2. To choose a number yourself, run `ryugu-cli limit --n 4`.
`ryugu-cli limit --n auto` returns to the automatic value. A space can
also hold its own tasks to fewer, so other spaces get the rest. For example, run
`ryugu-cli space-set --space work --cap 1`.

## Local state and worktrees

The default state directory is `~/.local/state/ryugu`.

When a Git repository is specified, each worker gets a dedicated worktree
and branch. Follow-up tasks reuse them. Worktrees are never deleted
automatically.

## Safety model

- External operations are recorded before execution.
- Unknown outcomes are not retried automatically.
- Permission cards accept only one answer.
- Worker capabilities are scoped to one attempt and stored hashed.
- Repository access can be restricted with `--allowed-root`. A `repo_path` on
  a remote host must be under that host's `rex_hosts[].allowed_roots`. A host
  without them accepts no `repo_path`. A config file with unknown keys or
  wrong types stops the daemon instead of being ignored.
- Chief can run commands only by name. It uses worker commands from
  `worker_cmds` and sidecars from `sidecar_cmds` in the config file.
  Arbitrary commands need the operator (GUI or `ryugu-cli`). A preset such
  as `cargo test` still runs code in the worker's worktree, and Chief
  can start it without a permission card, so add presets with that in mind.
- Remote GUI access uses SSH-forwarded Unix sockets, not a public TCP port.

Ryugu assumes a trusted local user and repository. It does not provide
strong isolation between processes running under the same UID. Workers run
as your user, so a worker that reads `operator.token` in the state directory
can do anything the operator can, including answering its own permission
cards. The bundled `claude-settings.json` denies Claude Code reads of the
token and database files under the default state directory, but that does
not stop shell commands. `install.sh` does not overwrite an existing
`~/.config/ryugu/claude-settings.json`. Copy its `permissions` block by hand
when upgrading. Treat permission cards as a check on a cooperative worker.
They do not isolate processes.
