#!/usr/bin/env bash
# Stateful fake `rex` for testing RexBackend without a Rex server.
# Supports the persistent-worker-session flow:
#   session inspect LABEL, new LABEL -- CMD..., run -s LABEL --label B -- CMD...,
#   capture/send -s LABEL -b BLOCK, block close -s LABEL BLOCK, kill LABEL
set -u
STATE="${FAKE_REX_STATE:-/tmp/ryugu-fake-rex}"
mkdir -p "$STATE/sessions" "$STATE/blocks"
LOG="${FAKE_REX_LOG:-$STATE/log}"
printf '%s\n' "$*" >>"$LOG"
# Optional server selector: rex -S SERVER <command...>
if [ "${1:-}" = "-S" ]; then
  export FAKE_REX_SERVER="$2"
  shift 2
fi

session_file() { printf '%s/sessions/%s' "$STATE" "$1"; }
block_file() { printf '%s/blocks/%s--%s' "$STATE" "$1" "$2"; }

case "${1:-}" in
  session)
    case "${2:-}" in
      inspect)
        [ -f "$(session_file "$3")" ] || { echo "no such session: $3" >&2; exit 1; }
        echo "{\"session_id\":\"session:fake-$3\",\"label\":\"$3\"}"
        ;;
      ls)
        printf '['
        first=1
        for f in "$STATE"/sessions/*; do
          [ -e "$f" ] || continue
          label="$(basename "$f")"
          [ $first -eq 1 ] || printf ','
          first=0
          printf '{"session_id":"session:fake-%s","label":"%s"}' "$label" "$label"
        done
        printf ']\n'
        ;;
      *) echo "fake-rex: unsupported $*" >&2; exit 1;;
    esac
    ;;
  new)
    label="$2"; shift 2
    while [ $# -gt 0 ] && [ "$1" != "--" ]; do shift; done
    shift
    : >"$(session_file "$label")"
    : >"$(block_file "$label" anchor)"
    nohup "$@" >/dev/null 2>&1 &
    echo "{\"session_id\":\"session:fake-$label\",\"label\":\"$label\",\"pid\":$!}"
    ;;
  run)
    shift
    session="" label=""
    while [ $# -gt 0 ] && [ "$1" != "--" ]; do
      case "$1" in
        -s) session="$2"; shift 2;;
        --label) label="$2"; shift 2;;
        --cwd|--ratio|-b) shift 2;;
        *) shift;;
      esac
    done
    shift
    [ -f "$(session_file "$session")" ] || { echo "no such session: $session" >&2; exit 1; }
    [ ! -e "$STATE/run-down" ] || { echo "cannot start a block" >&2; exit 1; }
    : >"$(block_file "$session" "$label")"
    nohup "$@" >/dev/null 2>&1 &
    echo "{\"session_id\":\"session:fake-$session\",\"block_id\":\"block:fake-$session-$label\",\"label\":\"$label\",\"pid\":$!}"
    ;;
  capture)
    shift
    session="" block=""
    while [ $# -gt 0 ]; do
      case "$1" in
        -s) session="$2"; shift 2;;
        -b) block="$2"; shift 2;;
        *) shift;;
      esac
    done
    if [ -n "$block" ]; then
      [ -f "$(block_file "$session" "$block")" ] || { echo "no such block: $block" >&2; exit 1; }
      echo "fake screen for $session/$block"
    else
      echo "fake screen for $session"
    fi
    ;;
  send|send-key)
    echo "sent"
    ;;
  block)
    case "${2:-}" in
      close)
        shift 2
        session=""
        while [ $# -gt 0 ]; do
          case "$1" in
            -s) session="$2"; shift 2;;
            *) block="$1"; shift;;
          esac
        done
        rm -f "$(block_file "$session" "$block")"
        echo "closed $session/$block"
        ;;
      inspect)
        shift 2
        session=""
        while [ $# -gt 0 ]; do
          case "$1" in
            -s) session="$2"; shift 2;;
            --json) shift;;
            *) block="$1"; shift;;
          esac
        done
        [ -f "$(block_file "$session" "$block")" ] || { echo "Error: block target \"$block\" not found" >&2; exit 3; }
        echo "{\"label\":\"$block\"}"
        ;;
      rename)
        echo "renamed"
        ;;
      ls)
        shift 2
        session=""
        while [ $# -gt 0 ]; do
          case "$1" in
            -s) session="$2"; shift 2;;
            *) shift;;
          esac
        done
        printf '['
        first=1
        for f in "$STATE"/blocks/"$session"--*; do
          [ -e "$f" ] || continue
          label="$(basename "$f" | sed "s/^$session--//")"
          [ $first -eq 1 ] || printf ','
          first=0
          printf '{"block_id":"block:fake-%s-%s","label":"%s"}' "$session" "$label" "$label"
        done
        printf ']\n'
        ;;
      call)
        session="" block=""
        shift 2
        while [ $# -gt 0 ]; do
          case "$1" in
            -s) session="$2"; shift 2;;
            -b) block="$2"; shift 2;;
            *) shift;;
          esac
        done
        [ -f "$(block_file "$session" "$block")" ] || { echo "no such block: $block" >&2; exit 1; }
        # program_status query: report from $STATE/program-status.json if present
        if [ -f "$STATE/program-status.json" ]; then
          cat "$STATE/program-status.json"
        else
          echo '{"state":"working","app":"fake"}'
        fi
        ;;
      *) echo "fake-rex: unsupported $*" >&2; exit 1;;
    esac
    ;;
  events)
    touch "$STATE/events.jsonl"
    exec tail -n +1 -F "$STATE/events.jsonl"
    ;;
  kill)
    rm -f "$(session_file "$2")"
    rm -f "$STATE/blocks/$2--"*
    echo "killed $2"
    ;;
  *)
    echo "fake-rex: unsupported $*" >&2; exit 1;;
esac
