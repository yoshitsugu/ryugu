#!/usr/bin/env bash
# Daemon with --backend rex against the fake rex:
# - one persistent session per worker across follow-up attempts
# - agent attempts are blocks in that session
# - sidecars start/capture/send/close without killing the session
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="$PWD/target/debug"
STATE="$(mktemp -d /tmp/ryugu-rex-e2e.XXXXXX)"
export HOME="$STATE/home"
mkdir -p "$HOME"
unset CLAUDE_CONFIG_DIR PI_CODING_AGENT_DIR PI_CODING_AGENT_SESSION_DIR
export RYUGU_STATE_DIR="$STATE" RYUGU_SOCKET="$STATE/ryugu.sock"
export FAKE_REX_STATE="$STATE/fake-rex" FAKE_REX_LOG="$STATE/fake-rex.log"
"$BIN/ryugu-daemon" --state-dir "$STATE" --socket "$RYUGU_SOCKET" \
  --backend rex --rex-bin "$PWD/scripts/fake-rex.sh" 2>"$STATE/daemon.log" &
DAEMON_PID=$!
trap 'kill $DAEMON_PID 2>/dev/null || true' EXIT
for _ in $(seq 1 50); do [ -S "$RYUGU_SOCKET" ] && break; sleep 0.1; done
CLI="$BIN/ryugu-cli"

answer_all() {
  sleep 1
  $CLI inbox | grep -oE 'req_[0-9a-f]+' | while read -r req; do
    $CLI answer --request "$req" --revision 1 --decision allow >/dev/null
  done
}
wait_done_count() {
  local want="$1"
  for _ in $(seq 1 50); do
    local n
    n="$($CLI status | grep -c ' done ' || true)"
    [ "$n" -ge "$want" ] && return 0
    sleep 0.2
  done
  $CLI status; cat "$STATE/daemon.log"; cat "$FAKE_REX_LOG"; exit 1
}

$CLI enqueue --title "rex backend task" --brief "via fake rex" >/dev/null
answer_all
wait_done_count 1
WORKER="$($CLI status | awk '/^worker /{print $2; exit}')"
[ -n "$WORKER" ]

# Follow-up for the same worker: same Rex session, new agent block.
$CLI enqueue --title "rex follow-up" --brief "same worker" --worker "$WORKER" >/dev/null
answer_all
wait_done_count 2

# Without a transcript the work log has what the last run printed.
$CLI transcript --worker "$WORKER" --json | grep -q '"output":"fake screen for'

# Sidecar lifecycle.
BLOCK="$($CLI sidecar --worker "$WORKER" --name tests --command 'echo sidecar-tests; sleep 30')"
$CLI sidecar-capture --block "$BLOCK" | grep -q 'sidecar-tests'
$CLI sidecar-send --block "$BLOCK" --text 'echo hello' >/dev/null
$CLI status | grep -q 'sidecar:tests'
# OSC 7501 blocked event for the sidecar reaches Ryugu state + manager.
mkdir -p "$FAKE_REX_STATE"
short="${WORKER#worker_}"
session="ryugu-worker-${short:0:16}"
cat >>"$FAKE_REX_STATE/events.jsonl" <<JSON
{"type":"session_event","payload":{"session_id":"session:fake-$session","event":{"type":"block_event","payload":{"block_id":"block:fake-$session-sidecar-tests","name":"program_status_changed","payload":{"label":"sidecar-tests","record":{"state":"blocked","kind":"question","app":"cargo","msg":"waiting for test input"}}}}}}
JSON
for _ in $(seq 1 50); do
  $CLI status | grep -q 'sidecar:tests\[blocked\]' && break
  sleep 0.2
done
$CLI status | grep -q 'sidecar:tests\[blocked\]'
$CLI chat-log | grep -q 'waiting for test input'
$CLI sidecar-close --block "$BLOCK" >/dev/null
if $CLI status | grep -q 'sidecar:tests'; then
  echo "sidecar still listed after close" >&2; exit 1
fi

# Adopt an existing Rex session created outside Ryugu.
"$PWD/scripts/fake-rex.sh" new manual-work --keep-open --json -- sh -c 'exec sh' >/dev/null
"$PWD/scripts/fake-rex.sh" run -s manual-work --label claude --keep-open --focus=false --json -- sh -c 'sleep 30' >/dev/null
"$PWD/scripts/fake-rex.sh" run -s manual-work --label logs --keep-open --focus=false --json -- sh -c 'sleep 30' >/dev/null
$CLI rex-sessions | grep -q '^manual-work '
ADOPTED="$($CLI adopt --session manual-work --name manual-work)"
[ -n "$ADOPTED" ]
$CLI status | grep -q 'sidecar:claude'
$CLI status | grep -q 'sidecar:logs'

# Cancelling an attempt interrupts/closes only its agent block and
# finalizes the task; the persistent session itself is never killed.
CANCEL_TASK="$($CLI enqueue --title "cancel me" --brief "wait for permission" --worker "$WORKER")"
sleep 1
$CLI cancel --task "$CANCEL_TASK" >/dev/null
for _ in $(seq 1 50); do
  $CLI status | grep -q 'cancelled' && break
  sleep 0.2
done
$CLI status | grep -q 'cancelled'
grep -q '^send-key -s ryugu-worker-.* -b agent-.* ctrl+c' "$FAKE_REX_LOG"

# Exactly one persistent session was created; attempts/sidecar were blocks.
[ "$(grep -c '^new ryugu-worker-' "$FAKE_REX_LOG")" -eq 1 ]
[ "$(grep -c '^run -s ryugu-worker-.*--label agent-' "$FAKE_REX_LOG")" -eq 3 ]
grep -q '^run -s ryugu-worker-.*--label sidecar-tests .*--split=below .* -b agent-' "$FAKE_REX_LOG"
grep -q '^block close -s ryugu-worker-.* sidecar-tests' "$FAKE_REX_LOG"
if grep -q '^kill ' "$FAKE_REX_LOG"; then
  echo "worker session was killed" >&2; cat "$FAKE_REX_LOG"; exit 1
fi
$CLI handoff --worker "$WORKER" | grep -q 'pick session ryugu-worker-'

# A run that could not start says why in the work log.
touch "$FAKE_REX_STATE/run-down"
$CLI enqueue --title "cannot start" --brief "no block" --worker "$WORKER" >/dev/null
for _ in $(seq 1 50); do
  $CLI status | grep -q ' failed ' && break
  sleep 0.2
done
LOG="$($CLI transcript --worker "$WORKER" --json)"
grep -q '"output_error":"the run recorded no output: .*cannot start a block' <<<"$LOG" ||
  { echo "the reason of a failed start is missing: $LOG" >&2; exit 1; }

# A folder that cannot be searched is named, without what its name would do
# to a terminal. Every user, root too, fails to open a link to itself.
SESSIONS="$HOME/.pi/agent/sessions"
mkdir -p "$SESSIONS"
CLOSED="$SESSIONS/$(printf 'a\033[2Jb')"
ln -s "$CLOSED" "$CLOSED"
LOG="$($CLI transcript --worker "$WORKER")"
grep -q 'Could not look for the history in .*2Jb' <<<"$LOG"
if grep -q "$(printf '\033')" <<<"$LOG"; then
  echo "a folder's name reached the terminal as it is" >&2; exit 1
fi
echo "REX BACKEND E2E OK"
