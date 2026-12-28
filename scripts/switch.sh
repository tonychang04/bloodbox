#!/usr/bin/env bash
# Checks that both versions can go on with each other's sandboxes. Pauses one, installs the other server,
# resumes it there, and then does the same on the way back.
#
#   sudo BLOODBOX_API_KEY=... scripts/switch.sh path/to/the/other/bloodbox
#
# Needs a server installed by deploy/install.sh, without sandboxes. Installs the first version again at the end.
set -euo pipefail

other=${1:?usage: switch.sh path/to/the/other/bloodbox}
url=http://127.0.0.1:8080
installed=/usr/local/bin/bloodbox
failed=0
work=$(mktemp -d)
cp "$installed" "$work/first"
trap 'install -m 755 "$work/first" "$installed"; systemctl restart bloodbox; rm -rf "$work"' EXIT

check() { # name, wanted, got
  if [ "$2" = "$3" ]; then echo "ok    $1"; else echo "FAIL  $1: wanted '$2', got '$3'"; failed=1; fi
}
api() { # method, path, curl options
  curl -sS -m 90 -X "$1" -H "Authorization: Bearer $BLOODBOX_API_KEY" "${@:3}" "$url/v1$2"
}
run() { # ID, command
  api POST "/sandboxes/$1/exec" -d "$(jq -n --arg command "$2" '{$command}')" | jq -r '.stdout // .code'
}
use() { # a server
  install -m 755 "$1" "$installed"
  systemctl restart bloodbox
  for _ in $(seq 50); do curl -fs -m 1 -o /dev/null "$url/healthz" && return; sleep 0.2; done
  echo "the other server did not start" >&2
  exit 1
}

if cmp -s "$other" "$installed"; then echo "both servers are the same" >&2; exit 1; fi
id=$(api POST /sandboxes -d '{"name":"moves"}' | jq -er .id)
run "$id" 'echo first > /work/note' >/dev/null
program=$(api POST "/sandboxes/$id/processes" -d '{"command":"echo started; echo $$ > /work/pid; exec sleep 1000"}' | jq -er .id)
is_alive='kill -0 "$(cat /work/pid)" && echo alive'
check "a program runs" alive "$(sleep 1; run "$id" "$is_alive")"
snapshot=$(api POST "/sandboxes/$id/snapshot" -d '{"name":"moves"}' | jq -er .id)

for server in "$other" "$work/first"; do
  name=$([ "$server" = "$other" ] && echo "the other version" || echo "the first version")
  check "a sandbox pauses before $name starts" paused "$(api POST "/sandboxes/$id/pause" | jq -r '.state // .message')"
  use "$server"
  check "$name knows it" paused "$(api GET "/sandboxes/$id" | jq -r '.state // .code')"
  check "$name resumes it" running "$(api POST "/sandboxes/$id/resume" -d '{}' | jq -r '.state // .message')"
  check "its files are there with $name" first "$(run "$id" 'cat /work/note')"
  check "its program still runs with $name" alive "$(run "$id" "$is_alive")"
  check "its program's output is there with $name" $'started\ntrue' \
    "$(api GET "/sandboxes/$id/processes/$program" | jq -r '(.output | rtrimstr("\n")), .running')"
  copy=$(api POST /sandboxes -d "$(jq -n --arg snapshot "$snapshot" '{$snapshot}')" | jq -r '.id // .message')
  check "$name starts one from the snapshot" first "$(run "$copy" 'cat /work/note')"
  api DELETE "/sandboxes/$copy"
done
api DELETE "/sandboxes/$id"
api DELETE "/snapshots/$snapshot"
exit "$failed"
