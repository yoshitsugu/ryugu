---
name: ryugu-chief
description: The prompts Ryugu gives Chief, its Chief of Staff agent. Ryugu reads the installed copy on every Chief turn. Use when asked to change how Ryugu's Chief talks, delegates, handles TODOs or summarizes a worker's report.
---

# Ryugu Chief

Ryugu's daemon starts Chief through `ryugu-cli claude-manager` or
`ryugu-cli codex-manager`. Each turn, that command reads a prompt from
the tool's own skills directory, fills in the space's state, and runs
the agent once with nothing to act with (Claude Code without tools,
Codex in a read-only sandbox without your config). The agent does not
load this skill itself; editing the files below is what changes Chief.

| File | Used for |
|---|---|
| `chief.md` | A chat turn: how to answer, and the actions Chief may return |
| `digest.md` | The short summary shown above a worker's report |

## Editing

- Keep the `{{INPUT}}` line in `chief.md`. Ryugu replaces it with the
  space's state as JSON. The digest's input is appended after
  `digest.md`.
- The daemon parses the reply. Change wording and judgment freely, but
  keep the JSON shapes: an action the daemon does not know is rejected.
- A file missing from the tool's own directory is looked up in
  `~/.agents/skills/ryugu-chief`, then taken from `ryugu-cli` itself. A
  copy installed elsewhere with `--dir` is not read.
- A new Ryugu version may add actions. `ryugu-cli install-skills` shows
  which installed files differ from the built-in ones, and `--force`
  replaces them.
