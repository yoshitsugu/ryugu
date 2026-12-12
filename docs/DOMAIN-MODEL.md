# Ryugu domain model

Ryugu's pure domain types live in `crates/ryugu-core/src/domain.rs`.
The guiding principle is to parse untrusted input once at a boundary and
then pass around values that cannot represent invalid combinations.

## Constrained types

Constructors enforce the invariant; callers do not repeat range
checks:

- `WorkerLimit`: 1..=64 (the automatic default from `WorkerLimit::auto`
  is 2..=8).
- `Priority`: -100..=100.
- `TaskTitle`: non-empty, at most 200 characters.
- `TaskBrief`: at most 20,000 characters.
- `IntervalSecs`: 60 seconds through 31 days.
- `DailyTime`: a valid `HH:MM` wall-clock time.
- `DetailConfig`: ordered, non-empty, duplicate-free `DetailSection`
  values.
- `SpaceName`: trimmed, 1..=40 characters, no control characters.
- `TaskId`, `WorkerId`, `AttemptId`, `OperationId`, `ScheduleId`,
  `RequestId`, and `SpaceId`: distinct identifier types, so one kind of
  ID cannot be passed where another is expected. `SpaceId::DEFAULT` is
  the space that everything from before spaces moves into.

## Choice types

Enums replace independent optional fields whose combinations used to
need runtime interpretation:

- `WorkerAssignment` is exactly one of `NewWorker`,
  `ExistingWorker(WorkerId)`, or `ContinuationOf(TaskId)`. A request
  cannot name both an existing worker and a continuation task, and a
  follow-up cannot also request a new worker name.
- `ScheduleTiming` is exactly one of `Interval(IntervalSecs)` or
  `Daily(DailyTime)`. A daily schedule without a time, or an interval
  schedule without an interval, cannot be constructed.
- `TaskStatus` and `AttemptState` remain the state-machine types;
  their allowed transitions are checked in `ryugu-core`.

## Workflows at the boundary

`UnvalidatedEnqueueRequest` and `UnvalidatedScheduleSpec` represent
JSON-shaped caller input. `EnqueueRequest::parse` and
`ScheduleSpec::parse` turn them into validated domain values or a
`DomainError`. The daemon's store accepts only the validated forms,
so persistence code does not re-check title length, priority range,
assignment ambiguity, or schedule shape.

JSON, SQLite rows, Rex output, and GTK state remain string-based at
their external edges. Conversion happens where those values enter
the domain, rather than leaking stringly-typed combinations through
the core.

## Next candidates

- Parse manager JSON-lines actions into a tagged `ManagerAction`
  enum instead of matching on `action["type"]` throughout execution.
- Carry typed IDs through `Claim`, spawn specifications, and the
  app's selection state.
- Model inbox answers and sidecar commands as choice types.
