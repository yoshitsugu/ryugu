# Ryugu

[![CI](https://github.com/yoshitsugu/ryugu/actions/workflows/ci.yml/badge.svg)](https://github.com/yoshitsugu/ryugu/actions/workflows/ci.yml)

Ryugu (竜宮) is a Linux desktop app for managing coding agents.
Give the manager a request, then open **Today** to see which workers
need your input. You can answer a question, review a result and ask the
same worker to continue without repeating the task.

[Try the demo](#try-the-demo) · [Set up Claude Code](docs/RUNNING-RYUGU.md#use-claude-code-for-real-requests) · [Daily controls](#daily-controls) · [Connect over SSH](docs/RUNNING-RYUGU.md#connect-to-another-manager)

![Today shows a worker asking for an export format, with CSV and JSON choices and a personal TODO in the list.](docs/ui.png)

## Try the demo

On a fresh setup, Ryugu uses simulated agents. **The demo writes a sample
file if you approve it.** It cannot perform the coding task or answer
general questions. Existing agent settings still apply.

From the repository root on Linux, use Rust 1.100.1 or later, GTK 4.12+
and libadwaita 1.5+.

**1. Build and start the daemon.** Replace `$HOME/src` with the directory
that holds your repositories. Leave this terminal open.

```bash
cargo build --workspace
./target/debug/ryugu-daemon --allowed-root "$HOME/src"
```

**2. Open the app** in another terminal from the same directory.

```bash
./target/debug/ryugu-app
```

Ryugu starts in Japanese. To switch to English, press **Ctrl+,** and
choose **English** in the first row (Language). Close Settings to apply
your choice. Ryugu remembers it on this device.

**3. Send a request.** Press **Alt+M**, type `Add tests for authentication`
and press Enter. Open **Today** with **Alt+1**. The demo asks for permission
to create `ryugu-result.txt` in the task workspace. Review the request,
then allow or deny it. If you allow it, open **Review** with **Alt+3**
to read the report.

<details>
<summary>Send the same request from the CLI</summary>

```bash
./target/debug/ryugu-cli chat --text "Add tests for authentication"
./target/debug/ryugu-cli status
```

</details>

For real work, [configure Claude Code](docs/RUNNING-RYUGU.md#use-claude-code-for-real-requests).
Workers run as your user. Use trusted repositories and review the
[safety model](docs/RUNNING-RYUGU.md#safety-model) before granting access.

## Daily controls

| I want to… | Open | Shortcut |
| --- | --- | --- |
| Ask the manager to start work | Chat with manager | Alt+M |
| Answer a question, retry a failure or manage TODOs | Today | Alt+1 |
| Check progress or inspect a worker | Work | Alt+2 |
| Review a report or a diff | Review | Alt+3 |
| Catch up on changes and past decisions | Handoff | Alt+4 |
| Manage workers, queues, inbox and schedules | Workers & queue | Alt+5 |
| Change language, theme or fonts | Settings | Ctrl+, |

- **Answer questions.** Move with Alt+↑ / Alt+↓. Press A–D to focus a choice,
  then Enter to send. Permission requests require a separate explicit decision.
- **Recover context.** Expand **Original request** for the task brief when available.
  You can read cards and compare choices without calling the model.
- **Defer an item.** Use **Later** for questions, decisions and personal TODOs.
  Times are local. TODOs return silently. A waiting worker still uses its slot.
- **Recover a failure.** Failed tasks stay in Today until you retry or dismiss them.
- **Continue a task.** Choose **Continue with this worker** in Work or Review.
  Choose **Ask only** for an answer without changes. Ryugu records a new task
  and resumes the worker session when available.
- **Talk directly to a worker.** Select it in the sidebar.
  [Interactive Rex workers](docs/RUNNING-RYUGU.md#interactive-terminals) accept
  terminal input. Process workers show a read-only log.
- **Resize chat.** Drag its left edge, or focus the divider and use Left,
  Right or Home (reset).

## Reference

- [Usage flows](docs/USAGE-FLOWS.md) · [Daily workflow plan](docs/DAILY-WORKFLOW-PLAN.md)
- [Worker limits](docs/RUNNING-RYUGU.md#worker-limits) · [Local state and worktrees](docs/RUNNING-RYUGU.md#local-state-and-worktrees) · [Usage limits](docs/USAGE-FLOWS.md#usage-limits)
- [Rex integration](docs/REX-INTEGRATION.md) · [Remote GUI](docs/REMOTE-GUI-DESIGN.md) · [Windows and WSL2](docs/WSL2-WINDOWS.md)
- [Manager design](docs/MANAGER.md) · [Domain model](docs/DOMAIN-MODEL.md) · [UI design rules](docs/UI-DESIGN-RULES.md) · [UI research](docs/UI-COGNITIVE-LOAD.md)

<details>
<summary>Architecture and development checks</summary>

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

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
scripts/full-verification.sh
scripts/cargo-deny-check.sh
```

</details>

**Experimental.** Terminal tabs display captured output. Remote GUI and some
Rex features still need hardware testing. Distribution uses a tarball and
`install.sh`. Voice input is unavailable.

## License

Apache License 2.0. See [LICENSE](LICENSE).
