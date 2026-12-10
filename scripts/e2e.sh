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
echo "E2E OK (state: $STATE)"
