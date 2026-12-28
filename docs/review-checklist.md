# Ryugu self-review checklist

> Status: current working checklist. Japanese version: [ja/review-checklist.md](ja/review-checklist.md).

Review against these points during and after implementation. Background
knowledge this is based on:

- Transactional outbox: the DB and external side effects cannot be made
  atomic, so record the intent in the same transaction and make resends
  safe with idempotency keys.
- Property testing of state machines: verify invariants at every step
  against random operation sequences (model-based / stateful PBT).
- SQLite operation: WAL, busy_timeout, foreign_keys, BEGIN IMMEDIATE,
  short write transactions, per-connection PRAGMAs.
- Unix sockets: directory/socket permissions and peer verification with
  SO_PEERCRED. Do not treat a local connection as trusted.

## Checklist

### Invariants and state machine
- [ ] New assignments never exceed the execution-slot reservation limit
      (including dispatching)
- [ ] At most one unreleased attempt per task
- [ ] No transitions out of terminal states (done/failed/cancelled)
- [ ] Only one answer is accepted for the same Inbox request
- [ ] Answers cannot be given from a card with an old revision
- [ ] The above hold in property tests over random operation sequences

### Crash windows and recovery
- [ ] Intent is persisted to operations before an external operation
- [ ] Unknown results are not resent automatically and wait for
      reconciliation (`mark_task_seen` is the documented exception)
- [ ] On daemon restart, unreleased attempts are detected and new dispatch
      stops
- [ ] A DB write failure is not treated as success

### Concurrency
- [ ] Task selection, attempt creation, and slot reservation happen in a
      single transaction
- [ ] Concurrent enqueue / concurrent answers / cancel-vs-complete races
      stay consistent
- [ ] A slow client does not block the scheduler
- [ ] Write transactions are short and do not span external calls

### Authentication, authorization, and input
- [ ] Allowed operations are separated by role (operator/reception/worker)
- [ ] A worker cannot operate on anything other than its own attempt
- [ ] Peer uid and socket permissions are verified
- [ ] Repo/cwd is verified to be within the allowed range (after symlink
      resolution)
- [ ] Commands are started with argument arrays, not shell string
      concatenation
- [ ] IPC line size, string lengths, priority, etc. have upper bounds
- [ ] Secrets such as tokens are not left in plaintext in logs or the DB
      (capabilities are stored hashed)

### Processes and artifacts
- [ ] Cancellation stops the whole process group
- [ ] Worktrees with uncommitted work are not deleted automatically
- [ ] The base commit SHA is recorded
- [ ] A worker's abnormal exit is not treated as success

### Observability and operation
- [ ] Audit events (with seq) remain in the same transaction as the state
      transition
- [ ] Reconnection is possible from snapshot + last_seq
- [ ] Errors are not swallowed; the reason appears in the Inbox or logs
