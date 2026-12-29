#!/usr/bin/env bash
# The questions and the report of a pi worker, from the end of its turns to
# the Inbox and back, with a fake pi that loads the real extension:
# - a reply Ryugu cannot take, or refuses, comes back to the model
# - the answer reaches the session, and only then counts as received
# - the report completes the task and adds its TODOs
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="$PWD/target/debug"
STATE="$(mktemp -d /tmp/ryugu-pi-relay-e2e.XXXXXX)"
export RYUGU_STATE_DIR="$STATE" RYUGU_SOCKET="$STATE/ryugu.sock"
export HOME="$STATE/home" FAKE_PI_LOG="$STATE/fake-pi.log"
export FAKE_PI_TURNS='[
  "I will ask which format to use.",
  "{\"ryugu\":\"question\",\"summary\":\"Which format?\"}",
  "```json\n{\"ryugu\":\"question\",\"summary\":\"Which format?\",\"decision_needed\":\"CSV or JSON\",\"background\":\"export\",\"impact\":\"the export waits\",\"recommendation\":\"CSV\"}\n```",
  "{\"ryugu\":\"result\",\"summary\":\"Exported\",\"tests\":\"ok\"}",
  "{\"ryugu\":\"result\",\"summary\":\"Exported as CSV\",\"tests_run\":\"ok\",\"todos\":[\"Tell the readers\"]}",
  "This turn must not come."
]'
mkdir -p "$STATE/bin" "$HOME"
printf '#!/bin/sh\nexec node --no-warnings --experimental-strip-types "%s" "$@"\n' \
  "$PWD/scripts/fake-pi.mjs" >"$STATE/bin/pi"
chmod +x "$STATE/bin/pi"
export PATH="$STATE/bin:$BIN:$PATH"
"$BIN/ryugu-daemon" --state-dir "$STATE" --socket "$RYUGU_SOCKET" \
  --worker-cmd-json "[\"$BIN/ryugu-cli\",\"worker\",\"--agent\",\"pi\"]" \
  2>"$STATE/daemon.log" &
DAEMON_PID=$!
trap 'kill $DAEMON_PID 2>/dev/null || true' EXIT
for _ in $(seq 1 50); do [ -S "$RYUGU_SOCKET" ] && break; sleep 0.1; done
CLI="$BIN/ryugu-cli"

fail() {
  echo "$1" >&2
  $CLI status; $CLI inbox; $CLI events --since 0
  cat "$STATE/daemon.log" "$FAKE_PI_LOG" "$STATE"/logs/* || true
  exit 1
}
has() { grep -qF -- "$1" <<<"$2"; }
wait_for() {
  for _ in $(seq 1 50); do
    has "$1" "$($2)" && return 0
    sleep 0.2
  done
  fail "timed out waiting for: $1"
}
inbox() { $CLI inbox; }
status() { $CLI status; }
events() { $CLI events --since 0; }
session() { cat "$FAKE_PI_LOG"; }

$CLI enqueue --title "pi task" --brief "Export the data." >/dev/null
wait_for "Which format?" inbox
has "nothing was delivered" "$(session)" || fail "a reply without a message was not returned"
has "decision_needed is required" "$(session)" || fail "a refused question was not returned"
REQ="$($CLI inbox | grep -oE 'req_[0-9a-f]+' | head -1)"
if has "answer_received" "$(events)"; then fail "received before it was answered"; fi
$CLI answer --request "$REQ" --revision 1 --text "CSV で"

wait_for " done " status
wait_for "Tell the readers" inbox
wait_for "answer_received" events
LOG="$(session)"
has "Ryugu Inbox answer (not permission): CSV で" "$LOG" || fail "the answer did not reach the session"
has 'unknown field `tests`' "$LOG" || fail "a refused report was not returned"
if has "must not come" "$LOG"; then fail "the session went on after its report"; fi
[ "$(grep -c '"said"' "$FAKE_PI_LOG")" = "$(grep -c 'of-another-extension' "$FAKE_PI_LOG")" ] ||
  fail "another extension's entry was dropped"
echo "PI RELAY E2E OK"
