#!/usr/bin/env bash
# UI verification under Xvfb: launch app against a live Rex-backed
# daemon (fake rex), open a worker ⋮ menu and its Sidecars/Handoff popovers,
# adopt a session from a remote host, then answer an Inbox card.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN="$PWD/target/debug"
STATE="$(mktemp -d /tmp/ryugu-ui.XXXXXX)"
export HOME="$STATE/home"
export RYUGU_STATE_DIR="$STATE" RYUGU_SOCKET="$STATE/ryugu.sock"
export FAKE_REX_STATE="$STATE/fake-rex" FAKE_REX_LOG="$STATE/fake-rex.log"
mkdir -p "$HOME/.config/ryugu" "$STATE/remote-state" "$STATE/remote-work"
# The clicks below are placed for the window without the space rail.
echo '{"show_spaces": false}' > "$HOME/.config/ryugu/app.json"
cat > "$HOME/.config/ryugu/config.json" <<EOF2
{"rex_hosts":[{"name":"build","server":"fake-build","ssh":"fakehost",
 "state_dir":"$STATE/remote-state","socket":"$RYUGU_SOCKET",
 "workspace_root":"$STATE/remote-work","cli":"$BIN/ryugu-cli",
 "worker_cmd":["$BIN/ryugu-cli","simulated-worker"],"worker_limit":1}]}
EOF2
PIDS=()
cleanup() { kill "${PIDS[@]}" 2>/dev/null || true; }
trap cleanup EXIT

"$BIN/ryugu-daemon" --state-dir "$STATE" --socket "$RYUGU_SOCKET" \
  --backend rex --rex-bin "$PWD/scripts/fake-rex.sh" \
  >"$STATE/daemon.log" 2>&1 < /dev/null &
PIDS+=($!)
sleep 0.5
"$BIN/ryugu-cli" chat --text "Add tests for authentication" >/dev/null
"$BIN/ryugu-cli" enqueue --title "CSV speedup" --brief "benchmark" >/dev/null
"$BIN/ryugu-cli" chat --text "Every day at 9, check for dependency updates" >/dev/null
"$PWD/scripts/fake-rex.sh" new manual-remote --keep-open --json -- sh -c 'exec sh' >/dev/null
"$PWD/scripts/fake-rex.sh" run -s manual-remote --label claude \
  --keep-open --focus=false --json -- sh -c 'sleep 30' >/dev/null
sleep 1

Xvfb :99 -screen 0 1440x950x24 >"$STATE/xvfb.log" 2>&1 < /dev/null &
PIDS+=($!)
sleep 1
DISPLAY=:99 "$BIN/ryugu-app" >"$STATE/app.log" 2>&1 < /dev/null &
PIDS+=($!)
sleep 3
shot() { DISPLAY=:99 import -window root "$STATE/$1.png"; }
shot ui-1

# First worker row: ⋮ menu, then Sidecars. This is a regression
# check for opening a second grabbing popover from the worker menu.
DISPLAY=:99 xdotool mousemove 686 101 click 1
sleep 1
shot ui-menu
DISPLAY=:99 xdotool mousemove 620 187 click 1
sleep 1
shot ui-sidecars
DISPLAY=:99 xdotool key Escape
sleep 0.5

# Reopen the menu, then Handoff.
DISPLAY=:99 xdotool mousemove 686 101 click 1
sleep 1
DISPLAY=:99 xdotool mousemove 620 157 click 1
sleep 1
shot ui-handoff
DISPLAY=:99 xdotool key Escape
sleep 0.5

# Adopt manual-remote from the build host.
DISPLAY=:99 xdotool mousemove 1243 67 click 1
sleep 1
shot ui-adopt
DISPLAY=:99 xdotool mousemove 1255 145 click 1
sleep 1
DISPLAY=:99 xdotool mousemove 1255 205 click 1
sleep 1
shot ui-adopt-build
DISPLAY=:99 xdotool mousemove 1255 180 click 1
sleep 1
shot ui-adopted
"$BIN/ryugu-cli" status | grep -q 'manual-remote host=build'

# QUEUE is the request list; WORKERS remains the agent list.
DISPLAY=:99 xdotool mousemove 500 67 click 1
sleep 1
shot ui-queue
DISPLAY=:99 xdotool mousemove 430 67 click 1
sleep 0.5

# Click first Inbox row, then the Allow button.
DISPLAY=:99 xdotool mousemove 500 498 click 1
sleep 1
shot ui-2
DISPLAY=:99 xdotool mousemove 765 744 click 1
sleep 2
shot ui-3

# Deny the remaining Inbox card from the UI.
DISPLAY=:99 xdotool mousemove 500 498 click 1
sleep 1
DISPLAY=:99 xdotool mousemove 865 744 click 1
sleep 2
shot ui-denied
"$BIN/ryugu-cli" status | grep -q 'Permission denied'

# Send a manager message from the UI.
DISPLAY=:99 xdotool mousemove 220 744 click 1 type --clearmodifiers 'status'
DISPLAY=:99 xdotool mousemove 320 744 click 1
sleep 2
shot ui-manager-send
"$BIN/ryugu-cli" chat-log | grep -q 'status'

# Toggle archived requests in QUEUE, then return to WORKERS.
DISPLAY=:99 xdotool mousemove 500 67 click 1
sleep 0.5
DISPLAY=:99 xdotool mousemove 360 101 click 1
sleep 1
shot ui-queue-archive
DISPLAY=:99 xdotool mousemove 430 67 click 1
sleep 0.5

# Show the finished worker before using its row menu.
DISPLAY=:99 xdotool mousemove 425 423 click 1
sleep 1
# Rename the auth worker through its row menu.
DISPLAY=:99 xdotool mousemove 686 147 click 1
sleep 1
DISPLAY=:99 xdotool mousemove 620 331 click 1
sleep 1
DISPLAY=:99 xdotool key ctrl+a
DISPLAY=:99 xdotool type --clearmodifiers 'renamed-ui'
DISPLAY=:99 xdotool key Return
sleep 1
shot ui-renamed
"$BIN/ryugu-cli" status | grep -q 'renamed-ui'

# Open Diff and Terminal tabs through the auth worker menu.
DISPLAY=:99 xdotool mousemove 686 101 click 1
sleep 1
DISPLAY=:99 xdotool mousemove 620 217 click 1
sleep 2
shot ui-diff
DISPLAY=:99 xdotool mousemove 686 101 click 1
sleep 1
DISPLAY=:99 xdotool mousemove 620 247 click 1
sleep 2
shot ui-terminal

# Settings and connection-profile popovers.
DISPLAY=:99 xdotool mousemove 1225 25 click 1
sleep 1
shot ui-settings-menu
# The ⚙ menu: Show spaces, then Settings….
DISPLAY=:99 xdotool mousemove 1145 112 click 1
sleep 1
shot ui-settings
DISPLAY=:99 xdotool mousemove 165 78 click 1
sleep 1
grep -q '"font_size":14' "$HOME/.config/ryugu/app.json"
DISPLAY=:99 xdotool key Escape
sleep 0.5
DISPLAY=:99 xdotool mousemove 100 776 click 1
sleep 1
shot ui-connection
DISPLAY=:99 xdotool key Escape
sleep 0.5

"$BIN/ryugu-cli" status >"$STATE/status.txt"
cat "$STATE/status.txt"
grep -q ' done ' "$STATE/status.txt"
echo "UI CLICK E2E OK"
echo "screenshots: $STATE/ui-1.png $STATE/ui-menu.png $STATE/ui-sidecars.png $STATE/ui-handoff.png $STATE/ui-adopt.png $STATE/ui-adopt-build.png $STATE/ui-adopted.png $STATE/ui-queue.png $STATE/ui-2.png $STATE/ui-3.png $STATE/ui-denied.png $STATE/ui-manager-send.png $STATE/ui-queue-archive.png $STATE/ui-renamed.png $STATE/ui-diff.png $STATE/ui-terminal.png $STATE/ui-settings.png $STATE/ui-connection.png"
cp "$STATE/ui-2.png" /tmp/ryugu-ui-detail.png
cp "$STATE/ui-menu.png" /tmp/ryugu-ui-worker-menu.png
cp "$STATE/ui-sidecars.png" /tmp/ryugu-ui-sidecars.png
cp "$STATE/ui-queue.png" /tmp/ryugu-ui-queue.png
cp "$STATE/ui-handoff.png" /tmp/ryugu-ui-handoff.png
cp "$STATE/ui-diff.png" /tmp/ryugu-ui-diff.png
cp "$STATE/ui-terminal.png" /tmp/ryugu-ui-terminal.png
cp "$STATE/ui-settings.png" /tmp/ryugu-ui-settings.png
cp "$STATE/ui-connection.png" /tmp/ryugu-ui-connection.png
