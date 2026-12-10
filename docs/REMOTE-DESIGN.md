# Remote Rex workers (implemented in v0.14.0)

Configure hosts in `~/.config/ryugu/config.json` under `rex_hosts`
(see `packaging/config.example.json`): `name`, `server` (Rex `-S`
selector, e.g. `ssh://you@build.example.com`), `ssh`, `state_dir`,
`socket`, `workspace_root`, `cli`, `worker_cmd`, `worker_limit`.

Placement is per worker (`workers.host`); follow-ups stay on the host.
Enqueue via manager natural language, CLI `--host`, or the IPC `host`
field. Host worker limits apply in addition to the global limit.

The daemon uses SSH (BatchMode) to prepare the remote worktree/workspace
and to place the brief plus a 0600 env file under the remote state dir.
Capability secrets never travel via `rex --env`. Exit markers are read
back over SSH (cached for 1s). Sidecars, capture/send, diff, adopt, and
the Rex event loop are host-aware.

Return path: the remote worker connects to the configured `socket`.
That socket must reach a Ryugu daemon (a daemon on that host, or an SSH
forward of the local daemon socket). Plain HTTP Rex listeners are not
assumed; SSH is the recommended transport.

Failure semantics stay: unknown outcomes block dispatch until
reconciled; a disconnected host is never auto-retried. Real remote Rex
hosts are not yet verified on hardware.
