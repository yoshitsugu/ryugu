#!/usr/bin/env bash
# The questions and the report of a pi worker, from the end of its turns to
# the Inbox and back, with a fake pi that loads the real extension:
# - a reply Ryugu cannot take, or refuses, comes back to the model
# - the answer reaches the session, and the report completes the task and
#   adds its TODOs
# - an answer the session did not go on with is not marked as received
# - a model that never writes a message is not asked for ever
# - after a restart of the daemon, which gives up on its workers, neither the
#   question nor the report is taken for delivered
set -euo pipefail
cd "$(dirname "$0")/.."
# As pi itself; from 22.18 on, node reads the extension's TypeScript.
node -e 'const [a, b] = process.versions.node.split("."); process.exit(a > 22 || (a == 22 && b >= 18) ? 0 : 1)' ||
  { echo "needs Node 22.18 or newer" >&2; exit 1; }
node --no-warnings scripts/pi-extension-test.mjs
BIN="$PWD/target/debug"
STATE="$(mktemp -d /tmp/ryugu-pi-relay-e2e.XXXXXX)"
export RYUGU_STATE_DIR="$STATE" RYUGU_SOCKET="$STATE/ryugu.sock"
export HOME="$STATE/home" FAKE_PI_LOGS="$STATE/fake-pi"
export FAKE_PI_TURNS='{
  "asks": [
    "I will ask which format to use.",
    "{\"ryugu\":\"question\",\"summary\":\"Which format?\"}",
    "```json\n{\"ryugu\":\"question\",\"summary\":\"Which format?\",\"decision_needed\":\"CSV or JSON\",\"background\":\"export\",\"impact\":\"the export waits\",\"recommendation\":\"CSV\"}\n```",
    "{\"ryugu\":\"result\",\"summary\":\"Exported\",\"tests\":\"ok\"}",
    "{\"ryugu\":\"result\",\"summary\":\"Exported as CSV\",\"tests_run\":\"ok\",\"todos\":[\"Tell the readers of https://github.com/o/r/pull/5\"]}",
    "This turn must not come."
  ],
  "stops-at-answer": [
    "{\"ryugu\":\"question\",\"summary\":\"Which color?\",\"decision_needed\":\"Red or blue\",\"background\":\"b\",\"impact\":\"i\",\"recommendation\":\"r\"}"
  ],
  "restarted": [
    "{\"ryugu\":\"question\",\"summary\":\"Which size?\",\"decision_needed\":\"S or L\",\"background\":\"b\",\"impact\":\"i\",\"recommendation\":\"r\"}",
    "{\"ryugu\":\"result\",\"summary\":\"Done in L\",\"todos\":[\"Not without the report\"]}"
  ],
  "only-talks": ["one", "two", "three", "four", "This turn must not come."]
}'
mkdir -p "$STATE/bin" "$HOME" "$FAKE_PI_LOGS"
printf '#!/bin/sh\nexec node --no-warnings "%s" "$@"\n' \
  "$PWD/scripts/fake-pi.mjs" >"$STATE/bin/pi"
chmod +x "$STATE/bin/pi"
export PATH="$STATE/bin:$BIN:$PATH"
CLI="$BIN/ryugu-cli"
start_daemon() {
  "$BIN/ryugu-daemon" --state-dir "$STATE" --socket "$RYUGU_SOCKET" \
    --worker-cmd-json "[\"$BIN/ryugu-cli\",\"worker\",\"--agent\",\"pi\"]" \
    2>>"$STATE/daemon.log" &
  DAEMON_PID=$!
  for _ in $(seq 1 50); do $CLI status >/dev/null 2>&1 && break; sleep 0.1; done
}
start_daemon
trap 'kill $DAEMON_PID 2>/dev/null || true' EXIT

fail() {
  echo "$1" >&2
  $CLI status || true
  $CLI inbox || true
  $CLI events --since 0 || true
  tail -n +1 "$STATE/daemon.log" "$FAKE_PI_LOGS"/* "$STATE"/logs/* || true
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
request() { grep -oE 'req_[0-9a-f]+' <<<"$($CLI inbox)" | head -1; }

ASKS="$($CLI enqueue --title asks --brief "Export the data.")"
wait_for "Which format?" inbox
SESSION="$(cat "$FAKE_PI_LOGS/asks.log")"
has "nothing was delivered" "$SESSION" || fail "a reply without a message was not returned"
has "decision_needed is required" "$SESSION" || fail "a refused question was not returned"
$CLI answer --request "$(request)" --revision 1 --text "CSV で"
wait_for "$ASKS done" status
wait_for "answer_received" events
wait_for "Tell the readers" inbox
SESSION="$(cat "$FAKE_PI_LOGS/asks.log")"
has "Ryugu Inbox answer (not permission): CSV で" "$SESSION" ||
  fail "the answer did not reach the session"
has 'unknown field `tests`' "$SESSION" || fail "a refused report was not returned"
if has "must not come" "$SESSION"; then fail "the session went on after its report"; fi
[ "$(grep -c '"said"' <<<"$SESSION")" = "$(grep -c 'of-another-extension' <<<"$SESSION")" ] ||
  fail "another extension's entry was dropped"

$CLI todo-done --request "$(request)" --revision 1
STOPS="$($CLI enqueue --title stops-at-answer --brief "b")"
wait_for "Which color?" inbox
$CLI answer --request "$(request)" --revision 1 --text "blue"
wait_for "$STOPS failed" status
has "blue" "$(cat "$FAKE_PI_LOGS/stops-at-answer.log")" || fail "the second answer did not come"
[ "$(events | grep -c answer_received)" = 1 ] || fail "received by a session that did not go on"

TALKS="$($CLI enqueue --title only-talks --brief "b")"
wait_for "$TALKS failed" status
[ "$(grep -c '"said"' "$FAKE_PI_LOGS/only-talks.log")" = 4 ] || fail "asked again more than 3 times"

LOST="$($CLI enqueue --title restarted --brief "b")"
wait_for "Which size?" inbox
kill -9 "$DAEMON_PID"
wait "$DAEMON_PID" 2>/dev/null || true
start_daemon
output() { cat "$STATE"/logs/*; }
wait_for "the report was not taken" output
has "closed without an answer" "$(cat "$FAKE_PI_LOGS/restarted.log")" ||
  fail "the model did not hear of the closed question"
has "$LOST needs_attention" "$(status)" || fail "the task is not left to the operator"
if has "Not without the report" "$(inbox)"; then fail "a TODO of a report that was not taken"; fi
if has "Independent review" "$(status)"; then fail "a pull request in a TODO was reviewed"; fi
echo "PI RELAY E2E OK"
