#!/usr/bin/env bash
# Ryugu Rex Phase-0 spike.
#
# Runs against the local Rex server on THIS machine and collects a
# small report directory (then a .tar.gz) that answers:
#   1. Rex version / API revision and socket location
#   2. session create + view + capture + send + wait + kill via CLI/API
#   3. OSC 7501 program-status events (working -> blocked -> done)
#      arriving on `rex events --json`, incl. kind/msg payload shape
#   4. terminal.program_status block method shape
#   5. Claude Code presence (version only; no config contents read)
#
# Safety: creates one session labelled ryugu-spike-<random> running
# fake-agent.sh (echo + OSC sequences + read one line), answers it,
# and kills the session at the end. Nothing else is touched.
# Review the report before sharing it: it contains the Rex API
# method list, the spike session's view/events/screen, and versions.
set -uo pipefail
cd "$(dirname "$0")"
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="ryugu-rex-spike-$STAMP"
mkdir -p "$OUT"
SUMMARY="$OUT/summary.txt"
: > "$SUMMARY"
note() { echo "$*" | tee -a "$SUMMARY"; }
pass() { note "PASS: $*"; }
fail() { note "FAIL: $*"; }
run() { # run <file> <cmd...>
    local file="$1"; shift
    { echo "\$ $*"; "$@"; echo "[exit $?]"; } >"$OUT/$file" 2>&1
}

if ! command -v rex >/dev/null 2>&1; then
    fail "rex CLI not found in PATH"
    note "Install/start Rex first, then re-run."
    tar -czf "$OUT.tar.gz" "$OUT"
    echo "report: $OUT.tar.gz"
    exit 1
fi
pass "rex CLI found: $(command -v rex)"

run version.txt rex version
grep -qiE 'revision|version' "$OUT/version.txt" \
    && pass "rex version captured" || fail "rex version output unexpected"
{
    echo "uid=$(id -u)"
    echo "XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-}"
    ls -l "/run/user/$(id -u)/rex/" 2>&1 || true
    env | grep -E '^REX_' | sed 's/=.*/=.../' || true
} > "$OUT/environment.txt" 2>&1
[ -S "/run/user/$(id -u)/rex/server.sock" ] \
    && pass "server socket at /run/user/$(id -u)/rex/server.sock" \
    || note "NOTE: no socket at /run/user/$(id -u)/rex/server.sock (see environment.txt)"

run api-version.json rex api call server.version
grep -q 'rex_version' "$OUT/api-version.json" \
    && pass "server.version API call" || fail "server.version API call"
run api-list.json rex api list --json
grep -q 'session.create' "$OUT/api-list.json" \
    && pass "api list --json captured (schemas for binding generation)" \
    || fail "api list --json"

LABEL="ryugu-spike-$RANDOM"
note "spike session label: $LABEL"
run session-new.json rex new "$LABEL" --keep-open --json -- sh "$PWD/fake-agent.sh"
grep -q 'session_id' "$OUT/session-new.json" \
    && pass "session created" || fail "session create"

# Stream events for the spike session in the background.
rex events -s "$LABEL" --json > "$OUT/events.jsonl" 2>"$OUT/events.err" &
EVENTS_PID=$!
sleep 2  # fake agent: working -> blocked

run session-view.json rex api call -s "$LABEL" session.view
grep -q 'block' "$OUT/session-view.json" \
    && pass "session.view" || fail "session.view"
run capture-blocked.txt rex capture -s "$LABEL" --trim
grep -q 'waiting for answer' "$OUT/capture-blocked.txt" \
    && pass "capture shows blocked prompt" || fail "capture while blocked"

# program_status block method (needs a block_id from session.view)
BLOCK_ID="$(python3 - "$OUT/session-view.json" <<'PY' 2>/dev/null || true
import json, re, sys
text = open(sys.argv[1]).read()
m = re.search(r'block:[0-9a-f-]{8,}', text)
print(m.group(0) if m else "")
PY
)"
if [ -n "$BLOCK_ID" ]; then
    note "block_id: $BLOCK_ID"
    run program-status.json rex api call -s "$LABEL" \
        com.superlogical.terminal.program_status \
        "{\"block_id\": \"$BLOCK_ID\", \"args\": {}}"
    grep -qi 'blocked' "$OUT/program-status.json" \
        && pass "program_status reports blocked" \
        || fail "program_status did not show blocked (see program-status.json)"
    run describe-program-status.txt rex api describe com.superlogical.terminal.program_status
else
    fail "could not extract block_id from session.view"
fi

# Answer the fake agent (address the block directly; a session-level
# send may land on another block) and wait for it to finish.
if [ -n "${BLOCK_ID:-}" ]; then
    run send-answer.txt rex send -b "$BLOCK_ID" --submit "yes"
else
    run send-answer.txt rex send -s "$LABEL" --submit "yes"
fi
for _ in 1 2 3 4 5; do
    sleep 1
    if [ -n "${BLOCK_ID:-}" ]; then
        run capture-done.txt rex capture -b "$BLOCK_ID" --trim
    else
        run capture-done.txt rex capture -s "$LABEL" --trim
    fi
    grep -q 'fake-agent: done' "$OUT/capture-done.txt" && break
    # Fallback: an explicit Enter key, in case --submit paste was held.
    if [ -n "${BLOCK_ID:-}" ]; then
        rex send-key -b "$BLOCK_ID" enter >>"$OUT/send-answer.txt" 2>&1 || true
    fi
done
note "--- send-answer.txt ---"
cat "$OUT/send-answer.txt" >> "$SUMMARY" 2>/dev/null || true
note "--- capture-done.txt ---"
cat "$OUT/capture-done.txt" >> "$SUMMARY" 2>/dev/null || true
grep -q 'fake-agent: done' "$OUT/capture-done.txt" \
    && pass "send --submit answered the agent" || fail "answer did not reach agent"

kill "$EVENTS_PID" 2>/dev/null || true
sleep 1
for needle in program_status_changed blocked child_exited; do
    grep -q "$needle" "$OUT/events.jsonl" \
        && pass "events contain $needle" \
        || fail "events missing $needle (see events.jsonl)"
done

run session-kill.txt rex kill "$LABEL"
grep -qiE 'error|not found' "$OUT/session-kill.txt" \
    && note "NOTE: kill reported an error (session may have closed on exit)" \
    || pass "session killed"

# Claude Code presence (version only).
if command -v claude >/dev/null 2>&1; then
    run claude-version.txt claude --version
    pass "claude CLI present"
else
    note "NOTE: claude CLI not in PATH"
fi
run rex-skill-help.txt rex skill --help

tar -czf "$OUT.tar.gz" "$OUT"
note "report: $OUT.tar.gz"
echo
cat "$SUMMARY"
