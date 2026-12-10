#!/usr/bin/env bash
# Fault-injection checks: git worktree, daemon kill -9 + restart
# reconciliation, cancel of a running worker.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="$PWD/target/debug"
STATE="$(mktemp -d /tmp/ryugu-fault.XXXXXX)"
export RYUGU_STATE_DIR="$STATE"
export RYUGU_SOCKET="$STATE/ryugu.sock"
CLI="$BIN/ryugu-cli"
DAEMON_PID=""
cleanup() { [ -n "$DAEMON_PID" ] && kill -9 "$DAEMON_PID" 2>/dev/null || true; }
trap cleanup EXIT

start_daemon() {
  "$BIN/ryugu-daemon" --state-dir "$STATE" --socket "$RYUGU_SOCKET" \
    --allowed-root "$STATE" 2>>"$STATE/daemon.log" &
  DAEMON_PID=$!
  for _ in $(seq 1 50); do [ -S "$RYUGU_SOCKET" ] && $CLI status >/dev/null 2>&1 && break; sleep 0.1; done
}

# --- git worktree task ---
REPO="$STATE/repo"; mkdir -p "$REPO"
git -C "$REPO" init -q
git -C "$REPO" config user.email t@example.com
git -C "$REPO" config user.name t
echo hello > "$REPO/README.md"
git -C "$REPO" add . && git -C "$REPO" commit -qm init
echo dirty >> "$REPO/README.md"   # uncommitted: must NOT enter worktree

start_daemon
$CLI limit --n 1
T=$($CLI enqueue --title "worktree task" --brief "do it" --repo "$REPO")
sleep 1
$CLI status
REQ=$($CLI inbox | grep -oE 'req_[0-9a-f]+' | head -1)
$CLI answer --request "$REQ" --revision 1 --decision allow
sleep 1
$CLI status | grep -q ' done '
WT=$(find "$STATE/worktrees" -maxdepth 1 -mindepth 1 -type d | head -1)
echo "worktree: $WT"
[ -f "$WT/ryugu-result.txt" ]
! grep -q dirty "$WT/README.md" && echo "uncommitted change correctly excluded"
git -C "$REPO" branch --list 'ryugu/*'

# --- kill -9 daemon mid-task, restart: unknown + dispatch blocked ---
T2=$($CLI enqueue --title "victim" --brief "will be orphaned")
sleep 1
$CLI status | grep -q 'waiting_permission'
kill -9 "$DAEMON_PID"; wait "$DAEMON_PID" 2>/dev/null || true
sleep 0.3
start_daemon
echo "--- after restart ---"
$CLI status
$CLI status | grep -q 'needs_attention'
$CLI status | grep -q 'unknown attempt'
T3=$($CLI enqueue --title "blocked" --brief "must not dispatch yet")
sleep 1
$CLI status | grep -A0 "$T3" | grep -q queued && echo "dispatch correctly blocked"
ATTEMPT=$($CLI status | grep -oE 'attempt_[0-9a-f]+' | head -1 || true)
# attempt id is not in status text; read it from the DB for the demo
ATTEMPT=$($CLI status | grep needs_attention | grep -oE 'attempt_[0-9a-f]+' | head -1)
echo "resolving unknown attempt $ATTEMPT"
$CLI resolve-unknown --attempt "$ATTEMPT" --action fail
sleep 1
$CLI status
# --- cancel a running worker ---
REQ=$($CLI inbox | grep -oE 'req_[0-9a-f]+' | head -1)
$CLI answer --request "$REQ" --revision 1 --decision allow
sleep 1
T4=$($CLI enqueue --title "cancel me" --brief "x")
sleep 1
$CLI cancel --task "$T4"
sleep 1
$CLI status | grep "$T4" | grep -q cancelled && echo "cancel OK"
$CLI status
echo "FAULT E2E OK (state: $STATE)"
