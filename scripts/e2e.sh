#!/usr/bin/env bash
# End-to-end smoke test: daemon + CLI + simulated workers.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="$PWD/target/debug"
STATE="$(mktemp -d /tmp/ryugu-e2e.XXXXXX)"
export RYUGU_STATE_DIR="$STATE"
export RYUGU_SOCKET="$STATE/ryugu.sock"
cleanup() { kill "$DAEMON_PID" 2>/dev/null || true; }
trap cleanup EXIT

"$BIN/ryugu-daemon" --state-dir "$STATE" --socket "$RYUGU_SOCKET" 2>"$STATE/daemon.log" &
DAEMON_PID=$!
for _ in $(seq 1 50); do [ -S "$RYUGU_SOCKET" ] && break; sleep 0.1; done

CLI="$BIN/ryugu-cli"
$CLI limit --n 2
T1=$($CLI enqueue --title "task one" --brief "first")
T2=$($CLI enqueue --title "task two" --brief "second")
T3=$($CLI enqueue --title "task three" --brief "third, must wait for a slot")
echo "enqueued: $T1 $T2 $T3"
sleep 1
$CLI status

# Answer the two open permission cards; the third task should then run.
answer_open() {
  $CLI inbox | grep -oE 'req_[0-9a-f]+' | while read -r req; do
    echo "answering $req"
    $CLI answer --request "$req" --revision 1 --decision allow
  done
}
answer_open
sleep 1
$CLI status
answer_open
sleep 1
$CLI status

# All three done, result files written.
DONE=$($CLI status | grep -c ' done ' || true)
echo "done count: $DONE"
[ "$DONE" = "3" ]
find "$STATE/workspaces" -name ryugu-result.txt | sort

# Spaces keep their conversation, tasks and schedules apart.
has() { grep -qF -- "$2" <<<"$1"; }
must_have() { has "$1" "$2" || { echo "missing: $2"; exit 1; }; }
must_lack() { ! has "$1" "$2" || { echo "unexpected: $2"; exit 1; }; }
# A worker without a transcript has what its run printed instead, read without
# holding up the daemon.
W1=$(grep -oE 'worker_[0-9a-f]+' <<<"$($CLI status)" | head -1)
must_have "$(timeout 20 $CLI transcript --worker "$W1" --json)" '"output":'
# An output that is gone is not an empty one.
mv "$STATE/logs" "$STATE/logs-away"
must_have "$($CLI transcript --worker "$W1" --json)" '"output_error":"No worker log file'
mv "$STATE/logs-away" "$STATE/logs"

$CLI space-add --name work --instructions "Work only."
TODO=$($CLI todo-add --space work --title "Review the notes")
must_have "$($CLI inbox --space work)" "Review the notes"
must_lack "$($CLI inbox)" "$TODO"
$CLI todo-done --request "$TODO" --revision 1
must_lack "$($CLI inbox --space work)" "$TODO"
SPACES=$($CLI spaces)
echo "$SPACES"
[ "$(grep -c . <<<"$SPACES")" = "2" ]
$CLI chat --space work --text "list scheduled tasks"
must_have "$($CLI chat-log --space work)" "list scheduled tasks"
must_lack "$($CLI chat-log)" "list scheduled tasks"
$CLI schedule --space work --title "nightly" --brief "b" --daily 03:00
must_have "$($CLI schedules --space work)" "nightly"
must_lack "$($CLI schedules)" "nightly"
T4=$(RYUGU_SPACE=work $CLI enqueue --title "task four" --brief "in work")
echo "enqueued in work: $T4"
sleep 1
WORK_STATUS=$(RYUGU_SPACE=work $CLI status)
must_have "$WORK_STATUS" "task four"
DEFAULT_STATUS=$($CLI status)
must_lack "$DEFAULT_STATUS" "task four"
# The permission card of task four waits in the work space.
must_have "$DEFAULT_STATUS" "need you in other spaces"
# A follow-up cannot be sent to a worker of another space.
W4=$(grep -oE 'worker_[0-9a-f]+' <<<"$WORK_STATUS" | head -1)
if ERR=$($CLI enqueue --space default --title "x" --brief "y" --worker "$W4" 2>&1); then
  echo "cross-space follow-up was accepted"; exit 1
fi
must_have "$ERR" "worker not found"

# A manager cannot act on another space. A stand-in manager runs whatever
# action the user's last message spells out.
kill "$DAEMON_PID"; wait "$DAEMON_PID" 2>/dev/null || true
RYUGU_RECEPTION_CMD_JSON='["python3","-I","-c","import json,sys\nd=json.load(sys.stdin)\nu=[m[\"body\"] for m in d[\"messages\"] if m[\"role\"]==\"user\"]\nprint(u[-1])"]' \
  "$BIN/ryugu-daemon" --state-dir "$STATE" --socket "$RYUGU_SOCKET" 2>>"$STATE/daemon.log" &
DAEMON_PID=$!
for _ in $(seq 1 50); do $CLI status >/dev/null 2>&1 && break; sleep 0.1; done
SCHED=$($CLI schedules --space work | grep -oE 'sched_[0-9a-f]+' | head -1)
act() { $CLI chat --space "$1" --text "$2"; }
must_have "$(act default "{\"type\":\"task_op\",\"op\":\"hold\",\"task_id\":\"$T4\"}")" \
  "Could not hold task: task not found"
must_have "$(act default "{\"type\":\"enqueue\",\"title\":\"x\",\"brief\":\"y\",\"worker_id\":\"$W4\"}")" \
  "Could not enqueue: worker not found"
must_have "$(act default "{\"type\":\"handoff\",\"worker_id\":\"$W4\"}")" \
  "Could not prepare handoff: worker not found"
must_have "$(act default "{\"type\":\"schedule_op\",\"op\":\"disable\",\"schedule_id\":\"$SCHED\"}")" \
  "schedule not found"
# A TODO of another space reads as missing to the manager, and a change
# based on an old revision is reported instead of applied.
TODO=$($CLI todo-add --space work --title "work todo")
must_have "$(act default "{\"type\":\"todo_op\",\"op\":\"done\",\"todo_id\":\"$TODO\",\"revision\":1}")" \
  "TODO not changed: not_found"
must_have "$(act default "{\"type\":\"enqueue\",\"title\":\"x\",\"brief\":\"y\",\"todo_id\":\"$TODO\"}")" \
  "Could not enqueue: not_found"
must_have "$(act work "{\"type\":\"todo_op\",\"op\":\"update\",\"todo_id\":\"$TODO\",\"revision\":1,\"priority\":\"A\"}")" \
  "TODO updated"
must_have "$(act work "{\"type\":\"todo_op\",\"op\":\"done\",\"todo_id\":\"$TODO\",\"revision\":1}")" \
  "changed after Chief read it"
must_have "$(act work "{\"type\":\"todo_op\",\"op\":\"done\",\"todo_id\":\"$TODO\",\"revision\":2}")" \
  "TODO done"
# The same action works in the schedule's own space.
must_have "$(act work "{\"type\":\"schedule_op\",\"op\":\"disable\",\"schedule_id\":\"$SCHED\"}")" \
  "Schedule disabled."
# Settings and tidying: a worker moves with its task and its request, and
# an idle space can be archived and brought back.
$CLI space-move-worker --worker "$W4" --space default
must_have "$($CLI status)" "task four"
must_lack "$(RYUGU_SPACE=work $CLI status)" "task four"
must_lack "$($CLI status)" "need you in other spaces"
if ERR=$($CLI space-set --space work --cap 0 2>&1); then
  echo "a cap of 0 was taken"; exit 1
fi
must_have "$ERR" "a number from 1 to 64"
$CLI space-set --space work --cap 1 --mute --position 0
SPACES=$($CLI spaces)
echo "$SPACES"
head -1 <<<"$SPACES" | grep -qF "work" || { echo "work is not first"; exit 1; }
must_have "$SPACES" "cap 1, muted"
if ERR=$($CLI space-archive --space default 2>&1); then
  echo "the default space was archived"; exit 1
fi
must_have "$ERR" "cannot be archived"
$CLI space-archive --space work
must_lack "$($CLI spaces)" "work"
if $CLI status --space work >/dev/null 2>&1; then
  echo "an archived space still answers"; exit 1
fi
$CLI space-unarchive --space work
must_have "$($CLI spaces)" "work"
echo "E2E OK (state: $STATE)"
