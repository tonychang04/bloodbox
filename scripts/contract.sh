#!/usr/bin/env bash
# Sends the same requests to a bloodbox server and checks every answer.
# Both versions must pass. Usage: scripts/contract.sh path/to/bloodbox
# Needs curl and sqlite3, and port 8080 must be free.
set -euo pipefail

server=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
work=$(mktemp -d)
pid=
failed=0
url=http://127.0.0.1:8080
key=0123456789abcdef0123456789abcdef01234567
export BLOODBOX_API_KEY=$key BLOODBOX_DB=$work/test.db

stop() {
  if [ -n "$pid" ]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" || true
    pid=
  fi
}
trap 'stop; rm -rf "$work"' EXIT

start() {
  if curl -s -m 1 -o /dev/null "$url/healthz"; then echo "port 8080 is already in use"; exit 1; fi
  "$server" >>"$work/log" 2>&1 &
  pid=$!
  for _ in $(seq 50); do
    curl -s -m 1 -o /dev/null "$url/healthz" && return
    sleep 0.1
  done
  cat "$work/log"; echo "the server did not start"; exit 1
}

check() { # name, wanted, got. A wanted number is the exact status; other text is part of the answer.
  local pass=
  if [[ "$2" =~ ^[0-9]{3}$ ]]; then [ "${3##* }" = "$2" ] && pass=1; else [[ "$3" == *"$2"* ]] && pass=1; fi
  if [ -n "$pass" ]; then echo "ok    $1"; else echo "FAIL  $1: wanted '$2', got '$3'"; failed=1; fi
}

call() { # method, path, body
  local args=(-s -m 5 -X "$1" -H "Authorization: Bearer $key" -w ' %{http_code}')
  [ -z "${3:-}" ] || args+=(-d "$3")
  curl "${args[@]}" "$url$2"
}

state() { sqlite3 "$BLOODBOX_DB" "SELECT state FROM sandboxes WHERE id = '$1'"; }

start
check "health needs no key" 200 "$(curl -s -w ' %{http_code}' "$url/healthz")"
check "a missing key is refused" 401 "$(curl -s -w ' %{http_code}' "$url/v1/sandboxes")"
check "a wrong key is refused" 401 "$(curl -s -H 'Authorization: Bearer wrong' -w ' %{http_code}' "$url/v1/sandboxes")"

made=$(call POST /v1/sandboxes '{"name":"demo"}')
id=$(grep -oE '[0-9a-f]{32}' <<<"$made" | head -1)
check "create" 201 "$made"
check "create returns a running sandbox" '"state":"running"' "$made"
check "get" '"name":"demo"' "$(call GET "/v1/sandboxes/$id")"
check "list" "$id" "$(call GET /v1/sandboxes)"
check "a bad name is refused" invalid_name "$(call POST /v1/sandboxes '{"name":"Bad Name"}')"
check "bad JSON is refused" invalid_json "$(call POST /v1/sandboxes '{nope')"
check "an array is refused" invalid_json "$(call POST /v1/sandboxes '["demo"]')"
check "an unknown field is refused" invalid_json "$(call POST /v1/sandboxes '{"nope":1}')"
check "an unknown route answers in JSON" '"code":"not_found"' "$(call GET /nope)"
check "a wrong method answers in JSON" '"code":"method_not_allowed"' "$(call PUT /v1/sandboxes)"
check "an unknown sandbox" 404 "$(call GET /v1/sandboxes/missing)"
check "deleting an unknown sandbox" 204 "$(call DELETE /v1/sandboxes/missing)"

for n in 2 3 4 5; do check "create number $n" 201 "$(call POST /v1/sandboxes)"; done
check "the limit is 5" limit_reached "$(call POST /v1/sandboxes)"
check "delete" 204 "$(call DELETE "/v1/sandboxes/$id")"
check "a deleted sandbox is gone" 404 "$(call GET "/v1/sandboxes/$id")"

sqlite3 "$BLOODBOX_DB" "INSERT INTO sandboxes(id, name, state, created_at) VALUES ('crash', '', 'starting', '2026-01-01T00:00:00Z')"
check "a starting sandbox can't be deleted" still_starting "$(call DELETE /v1/sandboxes/crash)"
"$server" >"$work/second" 2>&1 &
second=$!
for _ in $(seq 30); do kill -0 "$second" 2>/dev/null || break; sleep 0.1; done
if kill "$second" 2>/dev/null; then echo "it kept running" >>"$work/second"; fi
check "a second copy refuses to start" "could not listen on port 8080" "$(cat "$work/second")"
check "a second copy changes nothing" starting "$(state crash)"

stop; start
check "a restart marks it failed" failed "$(state crash)"
check "then it can be deleted" 204 "$(call DELETE /v1/sandboxes/crash)"
stop
if grep -q "$key" "$work/log"; then check "the key is not logged" absent present; else check "the key is not logged" absent absent; fi
exit "$failed"
