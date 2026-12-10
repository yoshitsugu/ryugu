#!/bin/sh
# Fake worker for the Rex spike: reports OSC 7501 states, blocks on a
# permission question, waits for one line of input, then finishes.
osc() { printf '\033]7501;%s\033\\' "$1"; }
msg=$(printf 'Allow spike write?' | base64 | tr -d '\n')
echo "fake-agent: starting"
osc "state=working:app=ryugu-spike:progress=10"
sleep 1
osc "state=blocked:kind=permission:app=ryugu-spike:msg=$msg"
echo "fake-agent: waiting for answer (type anything + Enter)"
read -r answer
echo "fake-agent: got answer: $answer"
osc "state=working:app=ryugu-spike:progress=90"
sleep 1
osc "state=done:app=ryugu-spike"
echo "fake-agent: done"
exit 3
