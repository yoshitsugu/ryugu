#!/usr/bin/env bash
# Remote connection profile with a fake SSH Unix-socket forwarder.
# This verifies profile loading, token permissions, tunnel lifecycle,
# daemon identity checking, and manager operation deduplication. It does
# not replace the Phase 0 check on real desktop/laptop hardware.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="$PWD/target/debug"
STATE="$(mktemp -d /tmp/ryugu-remote-profile.XXXXXX)"
DAEMON_STATE="$STATE/daemon"
SOCKET="$DAEMON_STATE/ryugu.sock"
export HOME="$STATE/home"
export XDG_CONFIG_HOME="$HOME/.config"
export XDG_RUNTIME_DIR="$STATE/runtime"
mkdir -p "$DAEMON_STATE" "$HOME" "$XDG_RUNTIME_DIR" "$STATE/bin"

cat >"$STATE/bin/fake-ssh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
forward=""
while [ $# -gt 0 ]; do
  case "$1" in
    -L) forward="$2"; shift 2 ;;
    -o) shift 2 ;;
    -N) shift ;;
    *) shift ;;
  esac
done
local_socket="${forward%%:*}"
remote_socket="${forward#*:}"
ln -s "$remote_socket" "$local_socket"
exec sleep 3600
EOF
chmod +x "$STATE/bin/fake-ssh"
export RYUGU_SSH_PROGRAM="$STATE/bin/fake-ssh"

RYUGU_STATE_DIR="$DAEMON_STATE" RYUGU_SOCKET="$SOCKET" \
  "$BIN/ryugu-daemon" --state-dir "$DAEMON_STATE" --socket "$SOCKET" \
  >"$STATE/daemon.log" 2>&1 &
DAEMON_PID=$!
cleanup() { kill "$DAEMON_PID" 2>/dev/null || true; }
trap cleanup EXIT
for _ in $(seq 1 50); do [ -S "$SOCKET" ] && break; sleep 0.1; done
[ -S "$SOCKET" ]

PROFILES="$XDG_CONFIG_HOME/ryugu/profiles"
mkdir -p "$PROFILES"
chmod 700 "$XDG_CONFIG_HOME" "$XDG_CONFIG_HOME/ryugu" "$PROFILES"
cp "$DAEMON_STATE/operator.token" "$PROFILES/desktop.token"
chmod 600 "$PROFILES/desktop.token"
cat >"$PROFILES/desktop.json" <<EOF
{
  "schema_version": 1,
  "name": "desktop",
  "display_name": "Desktop",
  "ssh_host": "desktop.example",
  "remote_socket": "$SOCKET",
  "token_file": "desktop.token"
}
EOF

CLI=(env -u RYUGU_STATE_DIR -u RYUGU_SOCKET "$BIN/ryugu-cli" --profile desktop)
"${CLI[@]}" status >/dev/null
"${CLI[@]}" chat --text "remote profile check" --operation-id op_remote_profile_123 >/dev/null
"${CLI[@]}" chat --text "remote profile check" --operation-id op_remote_profile_123 >/dev/null
count="$("${CLI[@]}" chat-log | grep -c '^user: remote profile check$')"
[ "$count" -eq 1 ]

cat >"$PROFILES/wrong.json" <<EOF
{
  "schema_version": 1,
  "name": "wrong",
  "ssh_host": "desktop.example",
  "remote_socket": "$SOCKET",
  "token_file": "desktop.token",
  "expected_daemon_id": "daemon_wrong123"
}
EOF
if env -u RYUGU_STATE_DIR -u RYUGU_SOCKET "$BIN/ryugu-cli" --profile wrong status >/dev/null 2>&1; then
  echo "expected daemon identity mismatch to fail" >&2
  exit 1
fi

echo "REMOTE PROFILE E2E OK"
