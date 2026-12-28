#!/usr/bin/env bash
# Uses the websites of two bloodbox servers in the same way, and compares every page and its headers.
# Usage: scripts/compare-web.sh path/to/rust/bloodbox path/to/blood/bloodbox. Needs curl and jq.
set -euo pipefail

[ $# = 2 ] || { echo "usage: compare-web.sh SERVER SERVER" >&2; exit 1; }
work=$(mktemp -d)
pids=()
trap 'kill "${pids[@]}" 2>/dev/null || true; rm -rf "$work"' EXIT
export BLOODBOX_API_KEY=0123456789abcdef0123456789abcdef01234567 BLOODBOX_BACKEND=fake
export BLOODBOX_CPUS=4 BLOODBOX_MEMORY_MB=4096 BLOODBOX_MIN_FREE_MEMORY_MB=0 BLOODBOX_PUBLIC_URL=https://box.test

# IDs, tokens, times and ports are different every time. The order of headers doesn't matter.
normalize() {
  tr -d '\r' | sed -E -e 's/[0-9a-f]{64}/SESSION/g' -e 's/[0-9a-f]{32}/ID/g' -e 's/>[0-9a-f]{8}(<| ·)/>SHORT\1/g' \
    -e 's/[0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}(:[0-9]{2}Z)?/TIME/g' -e "s/:$port/:PORT/g"
}
visit() { # name, path, curl options
  local answer
  answer=$(curl -s -m 10 -i -b "$jar" -c "$jar" "${@:3}" "$url$2")
  {
    echo "## $1"
    sed '/^\r*$/q' <<<"$answer" | grep -viE '^(date|content-length|connection|vary|HTTP/1.1 [0-9]+ .*):?' | grep -v '^HTTP' | normalize | tr '[:upper:]' '[:lower:]' | sort
    sed -nE '1s/^HTTP[^ ]* ([0-9]+).*/status \1/p' <<<"$answer"
    # One tag per line makes differences easy to find.
    sed '1,/^\r*$/d' <<<"$answer" | sed 's/></>\n</g' | normalize
  } >>"$out"
}
form() { visit "$1" "$2" -H "Origin: $url" "${@:3}"; }

use() { # server, port, output
  port=$2
  url=http://127.0.0.1:$port
  out=$3
  jar=$work/$port.cookies
  BLOODBOX_PORT=$port BLOODBOX_DB=$work/$port.db "$1" >"$work/$port.log" 2>&1 &
  pids+=($!)
  for _ in $(seq 50); do curl -s -m 1 -o /dev/null "$url/healthz" && break; sleep 0.1; done
  local id
  first() { curl -s -H "Authorization: Bearer $BLOODBOX_API_KEY" "$url/v1/$1" | jq -r "$2"; }

  visit "landing page" /
  visit "login page" /login
  visit "style" /style.css
  for script in xterm.js addon-fit.js terminal.js xterm.css; do visit "$script" "/$script"; done
  visit "panel without a session" /app
  form "a wrong key" /login -d key=wrong
  visit "a form from another website" /login -H "Origin: https://evil.test" -d key=wrong
  visit "a form without an origin" /login -d key=wrong
  visit "an unknown name" / -H "Host: evil.test"
  visit "a page that doesn't exist" /nope
  form "sign in" /login --data-urlencode "key=$BLOODBOX_API_KEY"
  form "sign in over https" /login -H "Host: box.test" -H "Origin: https://box.test" --data-urlencode "key=$BLOODBOX_API_KEY"
  visit "no sandboxes" /app
  local new="image=default&cpus=2&memory_mb=256&timeout_minutes=5"
  form "create" /app -d "name=demo&$new&internet=on&allow_hosts="
  form "create with a bad name" /app -d "name=Bad+Name&$new&internet=on&allow_hosts="
  form "create with a bad host" /app -d "name=&$new&internet=some&allow_hosts=%3Cb%3E"
  form "create limited" /app -d "name=&$new&internet=some&allow_hosts=*.a.com%0D%0Ab.com"
  form "create one that is paused later" /app -d "name=later&$new&internet=on&when_over=pause"
  id=$(first sandboxes '.[0].id')
  visit "a running sandbox" "/app/sandboxes/$id"
  visit "a limited sandbox" "/app/sandboxes/$(first sandboxes '.[1].id')"
  visit "a sandbox that is paused later" "/app/sandboxes/$(first sandboxes '.[2].id')"
  form "run a command" "/app/sandboxes/$id" --data-urlencode $'command=echo "<script>&\'"\r\nls'
  form "run nothing" "/app/sandboxes/$id" -d "command=+"
  form "start a program" "/app/sandboxes/$id/processes" --data-urlencode 'command=<b>serve</b> & wait'
  visit "a program" "/app/sandboxes/$id/processes/1"
  visit "a missing program" "/app/sandboxes/$id/processes/9"
  form "stop a program" "/app/sandboxes/$id/processes/1/stop" -d ""
  form "share a port" "/app/sandboxes/$id/ports" -d port=8000
  form "share port 0" "/app/sandboxes/$id/ports" -d port=0
  visit "with a program and a link" "/app/sandboxes/$id"
  form "remove a link" "/app/sandboxes/$id/ports/8000/delete" -d ""
  visit "terminal" "/app/sandboxes/$id/terminal"
  curl -s -X PUT -H "Authorization: Bearer $BLOODBOX_API_KEY" --data-binary 'content' "$url/v1/sandboxes/$id/files?path=/work/a%20b%22.txt"
  visit "download" "/app/sandboxes/$id/file?path=/work/a%20b%22.txt"
  visit "download nothing" "/app/sandboxes/$id/file?path=/nope"
  form "extend" "/app/sandboxes/$id/extend" -d timeout_minutes=60
  form "extend too long" "/app/sandboxes/$id/extend" -d timeout_minutes=9999
  form "snapshot" "/app/sandboxes/$id/snapshot" -d name=ready
  form "fork" "/app/sandboxes/$id/fork" -d count=1
  form "pause" "/app/sandboxes/$id/pause" -d ""
  visit "a paused sandbox" "/app/sandboxes/$id"
  form "run in a paused sandbox" "/app/sandboxes/$id" -d command=ls
  visit "overview" /app
  form "resume" "/app/sandboxes/$id/resume" -d timeout_minutes=5
  form "start a snapshot" "/app/snapshots/$(first snapshots '.[0].id')/start" -d ""
  form "delete a snapshot" "/app/snapshots/$(first snapshots '.[0].id')/delete" -d ""
  form "delete" "/app/sandboxes/$id/delete" -d ""
  visit "a deleted sandbox" "/app/sandboxes/$id"
  form "sign out" /logout -d ""
  visit "after signing out" /app
}

use "$1" "${PORT:-8111}" "$work/first"
use "$2" "$((${PORT:-8111} + 1))" "$work/second"
pages=$(grep -c '^## ' "$work/first")
if diff -U4 "$work/first" "$work/second" >"$work/diff"; then
  echo "ok    all $pages pages are the same"
else
  cut -c1-400 "$work/diff" | head -"${LINES_SHOWN:-120}"
  echo "FAIL  the websites are different"
  exit 1
fi
