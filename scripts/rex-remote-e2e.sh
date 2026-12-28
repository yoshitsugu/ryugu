#!/usr/bin/env bash
# Remote Rex host placement with fake rex (-S) and fake ssh.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="$PWD/target/debug"
STATE="$(mktemp -d /tmp/ryugu-rex-remote.XXXXXX)"
export HOME="$STATE/home"
# The transcript reader looks where these point when they are set; the
# fixtures below are planted under $HOME.
unset CLAUDE_CONFIG_DIR PI_CODING_AGENT_DIR PI_CODING_AGENT_SESSION_DIR CODEX_HOME
export RYUGU_STATE_DIR="$STATE" RYUGU_SOCKET="$STATE/ryugu.sock"
export FAKE_REX_STATE="$STATE/fake-rex" FAKE_REX_LOG="$STATE/fake-rex.log"
mkdir -p "$HOME/.config/ryugu" "$STATE/bin" "$STATE/remote-state" "$STATE/remote-work" "$STATE/remote-src"
cat > "$STATE/bin/ssh" <<'EOF'
#!/usr/bin/env bash
# fake ssh: skip -o options and target, run the script locally
while [ $# -gt 0 ]; do
  case "$1" in
    -o) shift 2;;
    *) shift; break;;
  esac
done
[ ! -e "$HOME/ssh-down" ] || { echo "no route to host" >&2; exit 255; }
exec sh -c "$1"
EOF
chmod +x "$STATE/bin/ssh"
export PATH="$STATE/bin:$PATH"
cat > "$HOME/.config/ryugu/config.json" <<EOF
{"rex_hosts":[{"name":"build","server":"fake-build","ssh":"fakehost",
 "state_dir":"$STATE/remote-state","socket":"$RYUGU_SOCKET",
 "workspace_root":"$STATE/remote-work","cli":"$BIN/ryugu-cli",
 "worker_cmd":["$BIN/ryugu-cli","simulated-worker"],"worker_limit":1,
 "allowed_roots":["$STATE/remote-src"]}]}
EOF
"$BIN/ryugu-daemon" --state-dir "$STATE" --socket "$RYUGU_SOCKET" \
  --backend rex --rex-bin "$PWD/scripts/fake-rex.sh" 2>"$STATE/daemon.log" &
DAEMON_PID=$!
trap 'kill $DAEMON_PID 2>/dev/null || true' EXIT
for _ in $(seq 1 50); do [ -S "$RYUGU_SOCKET" ] && break; sleep 0.1; done
CLI="$BIN/ryugu-cli"
$CLI enqueue --title "remote task" --brief "remote" --host build >/dev/null
sleep 1
$CLI inbox | grep -oE 'req_[0-9a-f]+' | while read -r req; do
  $CLI answer --request "$req" --revision 1 --decision allow >/dev/null
done
for _ in $(seq 1 80); do $CLI status | grep -q ' done ' && break; sleep 0.2; done
$CLI status | grep -q 'host=build'
$CLI status | grep -q ' done '
grep -q '^-S fake-build' "$FAKE_REX_LOG"
# env file was placed on the remote state dir with 0600
ls "$STATE/remote-state"/rex-attempt_*.env >/dev/null
[ "$(stat -c %a "$STATE"/remote-state/rex-attempt_*.env)" = "600" ]
# remote sidecar
WORKER="$($CLI status | sed -n 's/^worker \(worker_[0-9a-f]*\).*/\1/p' | head -1)"
$CLI sidecar --worker "$WORKER" --name tests --command "echo remote-sidecar" >/dev/null
$CLI status | grep -q 'sidecar:tests'
# the remote worker's Claude Code transcript is read over ssh
SESSION="$(python3 -c 'import sqlite3,sys; print(sqlite3.connect(sys.argv[1]).execute("SELECT claude_session_id FROM workers WHERE id=?", (sys.argv[2],)).fetchone()[0])' "$STATE/ryugu.db" "$WORKER")"
mkdir -p "$HOME/.claude/projects/-remote-work"
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"remote hello"}]}}' \
  > "$HOME/.claude/projects/-remote-work/$SESSION.jsonl"
$CLI transcript --worker "$WORKER" | grep -q '^worker: remote hello$'
# a follow-up on pi keeps the session ID; the newer transcript is read
mkdir -p "$HOME/.pi/agent/sessions/--remote-work--"
printf '%s\n' '{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"remote pi"}]}}' \
  > "$HOME/.pi/agent/sessions/--remote-work--/2026-12-28T00-00-00-000Z_$SESSION.jsonl"
touch -d '+1 minute' "$HOME/.pi/agent/sessions/--remote-work--"/*.jsonl
$CLI transcript --worker "$WORKER" | grep -q '^worker: remote pi$'
# Codex keeps its own ID, which its session hook leaves on the host
mkdir -p "$HOME/.codex/sessions/2026/12/28" "$HOME/.local/state/ryugu/codex-sessions"
printf 'cx-remote' > "$HOME/.local/state/ryugu/codex-sessions/$SESSION.seen"
printf '%s\n' '{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"remote codex"}]}}' \
  > "$HOME/.codex/sessions/2026/12/28/rollout-2026-12-28T00-00-00-cx-remote.jsonl"
touch -d '+2 minutes' "$HOME/.codex/sessions/2026/12/28"/*.jsonl
$CLI transcript --worker "$WORKER" | grep -q '^worker: remote codex$'
# after a run of a tool whose history is not read, the log says so and has
# what that run printed
tool() {
  python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("UPDATE attempts SET tool=? WHERE task_id IN (SELECT id FROM tasks WHERE worker_id=?)", (sys.argv[3], sys.argv[2])); c.commit()' \
    "$STATE/ryugu.db" "$WORKER" "$1"
}
# the simulated worker leaves none either, and is recorded when it starts
$CLI transcript --worker "$WORKER" | grep -q 'the history is from earlier runs'
tool unknown
LOG="$($CLI transcript --worker "$WORKER" --json)"
if grep -q '"output"' <<<"$LOG"; then
  echo "output of a run that has a transcript was returned" >&2; exit 1
fi
tool vibe
LOG="$($CLI transcript --worker "$WORKER" --json)"
tool unknown
grep -q 'remote codex' <<<"$LOG"
grep -q '"output":"fake screen for' <<<"$LOG"
grep -q 'the history is from earlier runs' <<<"$LOG"
# without ssh, what the last run printed still comes from Rex
touch "$HOME/ssh-down"
LOG="$($CLI transcript --worker "$WORKER" --json)"
grep -q '"output":"fake screen for' <<<"$LOG"
grep -q 'Could not read the history: .*no route to host' <<<"$LOG"
# with neither, the run is still named: a view may show another run's output
mv "$FAKE_REX_STATE/blocks" "$FAKE_REX_STATE/blocks-away"
LOG="$($CLI transcript --worker "$WORKER" --json)"
rmdir "$FAKE_REX_STATE/blocks" # which the fake rex makes again
mv "$FAKE_REX_STATE/blocks-away" "$FAKE_REX_STATE/blocks"
grep -q '"output_error":".*no such block' <<<"$LOG"
grep -q '"output_run":"att' <<<"$LOG"
grep -q 'Could not read the history: .*no route to host' <<<"$LOG"
if $CLI transcript --worker "$WORKER" >/dev/null 2>&1; then
  echo "a failed transcript read without output was not reported" >&2; exit 1
fi
rm "$HOME/ssh-down"
# remote repo_path: checked on the host against its allowed_roots
git init -q "$STATE/remote-src/app"
if $CLI enqueue --title "outside root" --brief "x" --host build --repo "$STATE/remote-work" >/dev/null 2>&1; then
  echo "remote repo_path outside allowed_roots was accepted" >&2; exit 1
fi
$CLI enqueue --title "inside root" --brief "x" --host build --repo "$STATE/remote-src/app" >/dev/null
# a follow-up for the remote worker is checked on that host, not locally
if $CLI enqueue --title "follow-up" --brief "x" --worker "$WORKER" --repo "$PWD" >/dev/null 2>&1; then
  echo "follow-up repo_path was not checked on the worker host" >&2; exit 1
fi
echo "REX REMOTE E2E OK"
