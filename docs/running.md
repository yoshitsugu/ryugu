# Running Ryugu

> Status: current user guide. Japanese version: [ja/running.md](ja/running.md).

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

## Choose the agent tool, model and effort

Chief and workers run on Claude Code, Codex, pi or Mistral Vibe. Name the
tool in the daemon config, with a model and an effort if you want other
than the tool's defaults:

```json
{
  "manager_cmd": ["ryugu-cli", "manager", "--agent", "codex", "--effort", "low"],
  "worker_cmd": ["ryugu-cli", "worker", "--agent", "claude", "--model", "opus"],
  "worker_cmds": {
    "claude": ["ryugu-cli", "worker", "--agent", "claude"],
    "claude-interactive": ["ryugu-cli", "worker", "--agent", "claude", "--interactive"],
    "codex": ["ryugu-cli", "worker", "--agent", "codex", "--effort", "high"],
    "codex-interactive": ["ryugu-cli", "worker", "--agent", "codex", "--interactive"],
    "pi": ["ryugu-cli", "worker", "--agent", "pi", "--model", "anthropic/claude-sonnet-5-5"],
    "pi-interactive": ["ryugu-cli", "worker", "--agent", "pi", "--interactive"],
    "vibe": ["ryugu-cli", "worker", "--agent", "vibe"],
    "vibe-interactive": ["ryugu-cli", "worker", "--agent", "vibe", "--interactive"]
  }
}
```

`--model` and `--effort` are passed on in each tool's own spelling, so
use the names that tool accepts. `--arg X` (repeatable, `--arg=--flag`
for a value starting with `--`) hands the tool any other argument.
`claude-worker`, `claude-manager` and `codex-manager` remain as short
forms. A command that names no known tool, or asks Chief for
`--interactive`, stops the daemon at startup. With the
Rex backend every worker runs in a Rex session, whichever tool it is.

| | Claude Code | Codex | pi | Mistral Vibe |
|---|---|---|---|---|
| Chief | no tools | read-only sandbox, without your config | no tools, extensions or MCP | approval policy `ask`: nothing that needs approval runs |
| Worker approvals | Inbox | Inbox (writes inside the workspace need none) | Inbox for shell commands, writes outside the workspace and other tools | Inbox for shell commands, writes outside the workspace and other tools; needs the Ryugu plugin |
| Follow-up in the same session | yes | yes | yes | yes (model and effort stay as first set) |
| `--interactive` | yes | yes | yes | yes |

What each worker can do without asking:

- **Every tool**: a plain `ryugu-cli` worker command (`report-result`,
  `ask-human`, `todo-add` and the like, with nothing chained to it) is
  allowed by the approval hook itself. A sandboxed tool has to ask
  before it can reach the daemon, and that question is not one for you.
- **Codex** writes inside the workspace and `/tmp` and reads anywhere;
  the network and writes elsewhere ask the Inbox. Reading anywhere
  includes Ryugu's state directory and its operator token. The sandbox
  keeps a worker from using the token without asking, but an approval
  card for a command that carries it would look like any other, so read
  cards for `ryugu-cli` commands. Ryugu passes its hooks with
  `--dangerously-bypass-hook-trust`, which also runs the hooks of your
  own Codex configuration without their trust check. Codex shows its
  folder-trust question in the terminal the first time an interactive
  worker runs in a directory; answer it there.
- **pi** has no approval prompts of its own, so the worker loads a
  small extension that asks `ryugu-cli` about each tool call, as Vibe's
  plugin does below. If you already confine pi another way,
  `--no-inbox-approvals` leaves the asking out.
  With either setting the extension also carries the worker's questions,
  its report and the TODOs in it: the worker ends a turn with them as
  JSON, and the extension runs `ryugu-cli` outside the worker's shell. So
  the shell can stay sandboxed without the daemon's socket or
  credentials. An Inbox answer continues the same session, and a message
  Ryugu refuses goes back to the worker to be corrected. When the
  daemon restarts it gives up on its workers, whichever tool they run:
  a run that waits for an answer ends, its question is closed, and a later
  report is kept only in the work log.
  This needs pi 0.87 or newer. Other `ryugu-cli` worker commands, such as the
  `todo-candidates` of a collection, still run in the shell. Permission
  dialogs from other extensions stay in pi's terminal.
- **Vibe** asks through a plugin that Vibe loads in every session:
  install it with `ryugu-cli install-skills --agent vibe`, which writes
  `~/.vibe/plugins/ryugu` (`VIBE_HOME` is honored). Its hooks do nothing
  in a Vibe that Ryugu did not start. A worker runs Vibe under the
  `auto-approve` policy and the plugin's hook decides instead.
  Without the plugin, or with one that differs from this version of
  `ryugu-cli`, a Vibe worker refuses to start, since nothing would ask.
  The worker turns the plugin on even where your config turns it off;
  only an administrator's setting can keep it off, and a setting that
  forbids `auto-approve` leaves the worker unable to run what the Inbox
  allowed. In your own Vibe sessions the plugin's hooks do nothing, but
  its skills are listed. Hooks from your `~/.vibe/hooks.toml` and from
  other plugins run too, some after Ryugu's: one that rewrites a tool
  call can make it differ from what the Inbox showed.

  For pi and Vibe the hook lets reading, the tool's own bookkeeping
  (Vibe's to-do list, its process output, its subagents, which run
  under the same hook) and writes inside the workspace through. Shell
  commands, writes elsewhere and every other tool ask the Inbox, and so
  do writes to the workspace's `.git`, `.vibe`, `.pi`, `.agents`,
  `.claude` and `.codex`, which run code later. Paths are judged after
  following symbolic links. Ryugu's state and config directories, other
  than the worker's own workspace in them, are closed to the file tools;
  a shell command can still read them once you approve it.

Report summaries and the usage meter are described for Claude Code
below; summaries work on every tool, the usage meter only for Claude
Code and Codex.

## Chief's prompts as skills

The prompts Ryugu ships are agent skills built into `ryugu-cli`:

| Skill | Content |
|---|---|
| `ryugu-chief` | `chief.md`, the prompt of a Chief chat turn, and `digest.md`, the prompt of a report summary |
| `ryugu-collect` | How a [collection task](archive/usage-flows.md#collect-todos-on-a-schedule) reports TODO candidates and awaited replies |

Ryugu works without installing them. Install them to read or change them:

```bash
ryugu-cli install-skills --agent claude,codex,agents   # or --dir PATH
ryugu-cli install-skills                               # show what is installed
```

`claude` writes to `~/.claude/skills`, `codex` to `~/.codex/skills`, `pi`
to `~/.pi/agent/skills` (`CLAUDE_CONFIG_DIR`, `CODEX_HOME` and
`PI_CODING_AGENT_DIR` are honored), `vibe` to the Ryugu plugin in
`~/.vibe/plugins/ryugu/skills`, together with the plugin's hooks, and
`agents` to `~/.agents/skills`, which several tools read.

- **Chief** reads `ryugu-chief` on every turn from its own tool's
  directory, then from `~/.agents/skills`, and uses the built-in prompt
  for a file found in neither. Chief runs without tools, so `ryugu-cli`
  reads the files; nothing has to be loaded by the agent.
- **A collection worker** always gets the built-in steps in its brief
  and is told to also follow `ryugu-collect` if its tool has that skill.
  Add your own steps per source to the installed copy; where the two
  differ, the brief wins.

Files in these directories become Chief's instructions, and Chief can
start workers. Treat `ryugu-chief` there like your tool's own settings,
`~/.agents/skills` included, where other installers also write.

A file you edited is never overwritten: installing again keeps it and
lists it, and `--force` replaces it. After upgrading Ryugu, run
`ryugu-cli install-skills` to see whether an installed copy differs from
the new version; an old `chief.md` does not know actions added since.
While Chief uses a copy that differs from the built-in prompt, each turn
says so in the daemon's log.

Chief on Codex runs `codex exec` in a read-only sandbox and without
your `config.toml`, so it gets no MCP servers and uses Codex's default
model unless `--model` says otherwise. Codex keeps its shell there, so
Chief on Codex can read files the daemon's user can read. Vibe keeps
whatever tools its connectors add; calls that need approval are denied,
and each Chief turn is saved as a Vibe session.

## Work log

**View work log** shows what a worker said and ran, also while it runs. A
running task's detail shows its last three steps without opening anything.
Ryugu reads them from the transcript the worker's tool keeps on the host
where the worker runs:

| Tool | Transcript | Moved by |
|---|---|---|
| Claude Code | `~/.claude/projects/*/<session-id>.jsonl` | `CLAUDE_CONFIG_DIR` |
| pi | `~/.pi/agent/sessions/*/*_<session-id>.jsonl` | `PI_CODING_AGENT_DIR`, `PI_CODING_AGENT_SESSION_DIR` |
| Codex | `~/.codex/sessions/*/*/*/rollout-*-<codex-id>.jsonl` | `CODEX_HOME` |

Codex names its sessions itself. The hook that Ryugu gives a Codex worker
writes that ID to `~/.local/state/ryugu/codex-sessions/<session-id>.seen` on
the worker's host, and the work log goes by it. A worker command that starts
`codex` itself, without `ryugu-cli`, has no such hook, so its history is not
found.

Give the variables absolute paths. They count as set for the daemon on this machine and for the SSH
login on a remote host, whose transcripts are read over SSH. A local Rex
worker runs in the Rex server's environment, so give the Rex server and the
daemon the same `HOME` and variables. pi's `sessionDir` setting is not read.

Print and interactive workers both have a transcript; the output of a
command still running is not in it. When a follow-up runs on another tool,
the work log shows the tool that wrote last. Mistral Vibe, simulated and
adopted workers have no transcript that Ryugu reads: the work log then shows
what the last run printed, as it does after a run that failed. The history of
earlier runs, if any, stays above it. The work log shows that output, and a
notice, also when the newest transcript is from another tool than the last
run, as when that run's transcript was deleted.

Claude Code deletes transcripts after 30 days by default
(`cleanupPeriodDays`), and transcript formats can change between releases,
so entries Ryugu does not recognize are skipped. A directory that Ryugu may
not read is passed over, and the work log names it.

A Codex session that Codex has compressed or archived is not read. Codex gets
a first result of a long command before the command ends and then waits for
the rest with `write_stdin` or `wait`, so the log shows the wait as the
running step. Newer Codex models run commands from a script. The log marks
the script as failed when it stops with an error, such as a denied call that
it does not catch, but not when a command in it only ended with an exit code
other than 0.

```bash
ryugu-cli transcript --worker WORKER_ID [--follow] [--json]
```

When the worker moves to another file, as in a follow-up on another tool, a
view that follows the transcript, such as `--follow`, shows the new file's
end. A file replaced under the same name is noticed only when it is shorter
than what was already read; one that has already grown past that point is
read on from the same byte offset.

With `--json`, the worker's history lists its newest 200 tasks and 500
requests, with summaries cut at 1,000 characters and at most 3 MiB of JSON in
all; `tasks_omitted` and `requests_omitted` count any older ones left out.

With `--json`, `entries` holds the steps. One with the `kind` `compact` is the
summary that stands in for earlier conversation; with `--follow`, an
`assistant` entry printed right before it can hold the same text.

With `--json`, `output` holds what the last run printed in the cases above
and when the history could not be read, or `output_error` why there is none:
it could not be read, or the run could not start. `output_run` says which run.

Tool output in a transcript can contain secrets. Only the operator reads it,
and it is not sent to Chief.

## Interactive terminals

To make every Claude Code worker interactive, set `"backend": "rex"` and
`"worker_cmd": ["ryugu-cli", "claude-worker", "--interactive"]` in the daemon
config. Approvals and results still go through Ryugu. If Claude Code asks
whether to trust a repository, review the prompt in the terminal yourself.
Ryugu reports a worker that has not started after a minute. See
[Rex integration](application-structure.md).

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

Select the worker's task and press **Use terminal** to open its terminal in
the details area. The button is there only for interactive workers; others
print to a terminal but take no input, and their raw output is under
**Standard output** in the worker's menu. If such a run stops at a prompt,
as for a passphrase, cancel the task and start it again on an interactive
command.
Click the terminal output or the input field to focus it. When the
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
[SSH and token setup](wsl2-windows.md#6-place-the-operator-token-and-connection-profile)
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
