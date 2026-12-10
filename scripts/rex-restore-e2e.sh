#!/usr/bin/env bash
# Rex session disappearance/restoration reconciliation.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="$PWD/target/debug"
STATE="$(mktemp -d /tmp/ryugu-rex-restore.XXXXXX)"
export RYUGU_STATE_DIR="$STATE" RYUGU_SOCKET="$STATE/ryugu.sock"
export FAKE_REX_STATE="$STATE/fake-rex" FAKE_REX_LOG="$STATE/fake-rex.log"
CLI="$BIN/ryugu-cli"
DAEMON_PID=""
start_daemon() {
  "$BIN/ryugu-daemon" --state-dir "$STATE" --socket "$RYUGU_SOCKET" \
    --backend rex --rex-bin "$PWD/scripts/fake-rex.sh" 2>>"$STATE/daemon.log" &
  DAEMON_PID=$!
  for _ in $(seq 1 50); do [ -S "$RYUGU_SOCKET" ] && return; sleep 0.1; done
  cat "$STATE/daemon.log"; exit 1
}
stop_daemon() {
  kill "$DAEMON_PID" 2>/dev/null || true
  wait "$DAEMON_PID" 2>/dev/null || true
  rm -f "$RYUGU_SOCKET"
}
trap 'stop_daemon' EXIT

start_daemon
$CLI enqueue --title "restore task" --brief "restore" >/dev/null
sleep 1
$CLI inbox | grep -oE 'req_[0-9a-f]+' | while read -r req; do
  $CLI answer --request "$req" --revision 1 --decision allow >/dev/null
done
for _ in $(seq 1 50); do $CLI status | grep -q ' done ' && break; sleep 0.2; done
SESSION="$($CLI status | sed -n 's/.*session=\([^ ]*\).*/\1/p' | head -1)"
AGENT="$($CLI status | sed -n 's/.*blocks=\[agent:\([^]]*\).*/\1/p' | head -1)"
[ -n "$SESSION" ] && [ -n "$AGENT" ]
stop_daemon

# Rex server/session disappears, then comes back with the same labels.
rm -f "$FAKE_REX_STATE/sessions/$SESSION" "$FAKE_REX_STATE/blocks/$SESSION--"*
start_daemon
for _ in $(seq 1 50); do $CLI status | grep -q 'rex=missing' && break; sleep 0.2; done
$CLI status | grep -q 'rex=missing'
stop_daemon

"$PWD/scripts/fake-rex.sh" new "$SESSION" --keep-open --json -- sh -c 'exec sh' >/dev/null
"$PWD/scripts/fake-rex.sh" run -s "$SESSION" --label "$AGENT" --keep-open --focus=false --json -- sh -c 'sleep 30' >/dev/null
start_daemon
for _ in $(seq 1 50); do $CLI status | grep -q 'rex=online' && break; sleep 0.2; done
$CLI status | grep -q 'rex=online'
$CLI chat-log | grep -q 'Rex session for .* was restored'
echo "REX RESTORE E2E OK"
