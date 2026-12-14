#!/usr/bin/env bash
# Interactive Claude Code workers (claude-worker --interactive) against
# the fake rex and a fake claude that, like the real one, stays at its
# prompt after a turn:
# - the slot is released by the Stop hook after report-result, and only
#   the agent block is closed
# - a follow-up resumes the same Claude session in a new block
# - a kept worker waits in standby without a slot, its block open until
#   the standby ends
# - a stop without a report keeps the slot and warns; cancel still ends it
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="$PWD/target/debug"
STATE="$(mktemp -d /tmp/ryugu-rex-interactive-e2e.XXXXXX)"
export RYUGU_STATE_DIR="$STATE" RYUGU_SOCKET="$STATE/ryugu.sock"
export FAKE_REX_STATE="$STATE/fake-rex" FAKE_REX_LOG="$STATE/fake-rex.log"
export FAKE_CLAUDE_LOG="$STATE/fake-claude.log"
export RYUGU_CLAUDE_SETTINGS="$PWD/packaging/claude/claude-settings.json"
export HOME="$STATE/home"
mkdir -p "$STATE/bin" "$HOME"
cat >"$STATE/bin/claude" <<'FAKE'
#!/usr/bin/env bash
# Fake interactive Claude Code: runs the hooks from --settings the way a
# real session does, then idles at its "prompt".
set -u
settings="" prompt=""
while [ $# -gt 0 ]; do
  case "$1" in
    --settings) settings="$2"; shift 2;;
    --resume|--session-id) printf '%s %s\n' "$1" "$2" >>"$FAKE_CLAUDE_LOG"; shift 2;;
    -p) echo "-p" >>"$FAKE_CLAUDE_LOG"; shift;;
    *) prompt="$1"; shift;;
  esac
done
hook() {
  python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["hooks"][sys.argv[2]][-1]["hooks"][0]["command"])' \
    "$settings" "$1"
}
echo '{}' | sh -c "$(hook SessionStart)"
case "$prompt" in
  *no-report*) ;;
  *) ryugu-cli report-result --summary "fake interactive done" >/dev/null;;
esac
echo '{}' | sh -c "$(hook Stop)"
sleep 20
FAKE
chmod +x "$STATE/bin/claude"
export PATH="$STATE/bin:$BIN:$PATH"
"$BIN/ryugu-daemon" --state-dir "$STATE" --socket "$RYUGU_SOCKET" \
  --backend rex --rex-bin "$PWD/scripts/fake-rex.sh" \
  --worker-cmd-json "[\"$BIN/ryugu-cli\",\"claude-worker\",\"--interactive\"]" \
  2>"$STATE/daemon.log" &
DAEMON_PID=$!
trap 'kill $DAEMON_PID 2>/dev/null || true' EXIT
for _ in $(seq 1 50); do [ -S "$RYUGU_SOCKET" ] && break; sleep 0.1; done
CLI="$BIN/ryugu-cli"

fail() {
  echo "$1" >&2
  $CLI status; cat "$STATE/daemon.log" "$FAKE_REX_LOG" "$FAKE_CLAUDE_LOG"; exit 1
}
# Reads whole outputs before matching: grep -q may close the pipe early,
# which fails a pipeline under pipefail.
status() { local out; out="$($CLI status)"; printf '%s\n' "$out"; }
has() { grep -q "$1" <<<"$2"; }
wait_for() {
  for _ in $(seq 1 50); do
    eval "$1" && return 0
    sleep 0.2
  done
  fail "timed out waiting for: $1"
}
closed_agent_blocks() { grep -c '^block close -s ryugu-worker-.* agent-' "$FAKE_REX_LOG" || true; }

$CLI enqueue --title "interactive task" --brief "report and stop" >/dev/null
wait_for 'has " done " "$(status)"'
wait_for 'has "^workers: 0/" "$(status)"'
wait_for '[ "$(closed_agent_blocks)" -eq 1 ]'
WORKER="$(awk '/^worker /{print $2; exit}' <<<"$(status)")"
[ -n "$WORKER" ] || fail "no worker"
grep -q '^--session-id ' "$FAKE_CLAUDE_LOG" || fail "first attempt did not start a session"

$CLI enqueue --title "interactive follow-up" --brief "same worker" --worker "$WORKER" >/dev/null
wait_for '[ "$(grep -c " done " <<<"$(status)")" -ge 2 ]'
wait_for '[ "$(closed_agent_blocks)" -eq 2 ]'
FIRST_ID="$(awk '$1 == "--session-id" {print $2; exit}' "$FAKE_CLAUDE_LOG")"
grep -qx -- "--resume $FIRST_ID" "$FAKE_CLAUDE_LOG" || fail "follow-up did not resume the first session"
if grep -q '^-p$' "$FAKE_CLAUDE_LOG"; then fail "interactive worker ran with -p"; fi

# Standby: the slot is released but the Claude Code block stays open until
# the standby ends.
KEPT="$($CLI enqueue --title "kept task" --brief "keep the session" --worker "$WORKER" --keep-worker)"
wait_for 'has "^$KEPT done" "$(status)"'
wait_for 'has "^workers: 0/" "$(status)"'
sleep 6 # one finished-block sweep
[ "$(closed_agent_blocks)" -eq 2 ] || fail "the standby block was closed"
$CLI end-standby --task "$KEPT" >/dev/null
wait_for '[ "$(closed_agent_blocks)" -eq 3 ]'

SILENT="$($CLI enqueue --title "silent task" --brief "no-report" --worker "$WORKER")"
wait_for 'has "stopped without reporting" "$($CLI chat-log)"'
has "^workers: 1/" "$(status)" || fail "a stop without a report released the slot"
has "^$SILENT active" "$(status)" || fail "silent task is not active"
$CLI cancel --task "$SILENT" >/dev/null
wait_for 'has "^$SILENT cancelled" "$(status)"'
wait_for 'has "^workers: 0/" "$(status)"'

[ "$(grep -c '^new ryugu-worker-' "$FAKE_REX_LOG")" -eq 1 ] || fail "worker session was recreated"
if grep -q '^kill ' "$FAKE_REX_LOG"; then fail "worker session was killed"; fi
echo "REX INTERACTIVE E2E OK"
