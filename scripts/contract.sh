#!/usr/bin/env bash
# Sends the same requests to a bloodbox server and checks every answer.
# Both versions must pass. Usage: scripts/contract.sh path/to/bloodbox
# Needs curl, jq and sqlite3, and port 8080 must be free, or set PORT to another one.
set -euo pipefail

server=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
work=$(mktemp -d)
pid=
failed=0
port=${PORT:-8080}
url=http://127.0.0.1:$port
key=0123456789abcdef0123456789abcdef01234567
export BLOODBOX_API_KEY=$key BLOODBOX_DB=$work/test.db BLOODBOX_PORT=$port BLOODBOX_BACKEND=fake
export BLOODBOX_CPUS=4 BLOODBOX_MEMORY_MB=4096 BLOODBOX_MIN_FREE_MEMORY_MB=0 BLOODBOX_MAX_SAVED=2

stop() {
  if [ -n "$pid" ]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" || true
    pid=
  fi
}
trap 'stop; rm -rf "$work"' EXIT

start() {
  if curl -s -m 1 -o /dev/null "$url/healthz"; then echo "port $port is already in use"; exit 1; fi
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
check "a second copy refuses to start" "could not listen on port $port" "$(cat "$work/second")"
check "a second copy changes nothing" starting "$(state crash)"

for each in $(call GET /v1/sandboxes | grep -oE '"id":"[0-9a-f]{32}"' | cut -d'"' -f4); do call DELETE "/v1/sandboxes/$each" >/dev/null; done
call DELETE "/v1/sandboxes/$id" >/dev/null

# From here on, answers are compared as JSON, so a missing or extra field is noticed too.
json() { call "$@" | sed 's/ [0-9]*$//' | jq -cS "${filter:-.}" 2>&1; }
same() { # name, wanted, got. Exactly the same JSON.
  if [ "$(jq -cS . <<<"$2")" = "$3" ]; then echo "ok    $1"; else echo "FAIL  $1: wanted '$2', got '$3'"; failed=1; fi
}
box() { json POST /v1/sandboxes "${1:-}" | jq -r '.id // .code'; }

id=$(box '{"name":"demo","cpus":2,"memory_mb":256,"timeout_minutes":5}')
filter='del(.id, .created_at, .expires_at)' same "a sandbox has these fields" '{"name":"demo","state":"running","reason":"","image":"default","cpus":2,"memory_mb":256,"internet":true,"allow_hosts":[],"secrets":[],"pause_on_timeout":false}' \
  "$(filter='del(.id, .created_at, .expires_at)' json GET "/v1/sandboxes/$id")"
check "times are whole seconds in UTC" true "$(filter='[.created_at, .expires_at] | map(test("^[0-9-]{10}T[0-9:]{8}Z$")) | all' json GET "/v1/sandboxes/$id")"
same "the server describes itself" '{"images":["default"],"can_save":true,"can_filter":true,"limits":{"max_sandboxes":5,"cpus":16,"memory_mb":6144,"min_free_memory_mb":0,"max_saved":2},"used":{"sandboxes":2,"cpus":2,"memory_mb":256,"saved":0}}' \
  "$(filter='.used.cpus -= 1 | .used.memory_mb -= 512' json GET /v1/server)"
for bad in '{"cpus":9}=invalid_cpus' '{"memory_mb":1}=invalid_memory' '{"timeout_minutes":0}=invalid_timeout' '{"image":"none"}=invalid_image' '{"snapshot":"none"}=not_found'; do
  check "${bad%=*} is refused" "${bad##*=}" "$(call POST /v1/sandboxes "${bad%=*}")"
done

one=/v1/sandboxes/$id
same "a command runs" '{"stdout":"fake: echo hi\n","stderr":"","exit_code":0,"timed_out":false,"truncated":false}' "$(json POST "$one/exec" '{"command":"echo hi","env":{"A":"b"},"cwd":"/work"}')"
check "an empty command is refused" invalid_command "$(call POST "$one/exec" '{"command":" "}')"
check "a bad variable is refused" invalid_command "$(call POST "$one/exec" '{"command":"ls","env":{"A=B":"c"}}')"
check "a too long command is refused" invalid_timeout "$(call POST "$one/exec" '{"command":"ls","timeout_seconds":601}')"
check "a file can be written" 204 "$(call PUT "$one/files?path=/work/a%20b/c.txt" 'hello')"
check "and read" "hello 200" "$(call GET "$one/files?path=/work/a%20b/c.txt")"
same "folders are listed" '[{"name":"a b","is_dir":true,"bytes":0}]' "$(json GET "$one/files/list?path=/work")"
same "files are listed" '[{"name":"c.txt","is_dir":false,"bytes":5}]' "$(json GET "$one/files/list?path=/work/a%20b/")"
check "a missing file" 404 "$(call GET "$one/files?path=/nope")"
check "a relative path is refused" invalid_path "$(call GET "$one/files?path=nope")"
check "no path is refused" invalid_path "$(call GET "$one/files")"
later=$(filter=.expires_at json POST "$one/extend" '{"timeout_minutes":60}')
check "a sandbox can be extended" true "$([[ "$later" > "$(date -u +'"%Y-%m-%dT%H:%M:%SZ"')" ]] && echo true)"
check "but never shortened" "$later" "$(filter=.expires_at json POST "$one/extend" '{"timeout_minutes":1}')"

same "a program starts" '{"id":1,"command":"serve","running":false,"exit_code":0}' "$(json POST "$one/processes" '{"command":"serve"}')"
same "programs are listed" '[{"id":1,"command":"serve","running":false,"exit_code":0}]' "$(json GET "$one/processes")"
same "its output is read from an offset" '{"id":1,"command":"serve","running":false,"exit_code":0,"output":"serve\n","offset":6,"next_offset":12}' "$(json GET "$one/processes/1?offset=6&wait_seconds=1")"
check "its output can be followed" 'fake: serve' "$(curl -s -m 10 -H "Authorization: Bearer $key" "$url$one/processes/1/follow" || echo " but it did not end")"
check "following a missing program" 404 "$(call GET "$one/processes/9/follow")"
same "it can be stopped" '{"id":1,"command":"serve","running":false,"exit_code":0}' "$(json DELETE "$one/processes/1")"
check "a missing program" 404 "$(call GET "$one/processes/9")"
check "a program that isn't a number" invalid_id "$(call GET "$one/processes/x")"
check "an offset that isn't a number" invalid_request "$(call GET "$one/processes/1?offset=x")"
check "a too long wait is refused" invalid_timeout "$(call GET "$one/processes/1?wait_seconds=31")"

link=$(json POST "$one/ports" '{"port":8000}')
check "a port gets a secret link" true "$(jq -r ".url | test(\"^http://[0-9a-f]{32}\\\\.preview\\\\.localhost:$port$\")" <<<"$link")"
same "sharing it again gives the same link" "$link" "$(json POST "$one/ports" '{"port":8000}')"
same "links are listed" "[$link]" "$(json GET "$one/ports")"
check "port 0 is refused" invalid_port "$(call POST "$one/ports" '{"port":0}')"
check "a link can be removed" 204 "$(call DELETE "$one/ports/8000")"
same "then it's gone" '[]' "$(json GET "$one/ports")"

same "pausing stops the clock" '["paused",""]' "$(filter='[.state, .expires_at]' json POST "$one/pause")"
check "a paused sandbox runs nothing" '"code":"paused"' "$(call POST "$one/exec" '{"command":"ls"}')"
check "resuming" '"state":"running"' "$(call POST "$one/resume")"
check "resuming twice" already_running "$(call POST "$one/resume")"
check "files survive a pause" hello "$(call GET "$one/files?path=/work/a%20b/c.txt")"
copies=$(json POST "$one/fork" '{"count":2,"name":"copy"}')
same "a fork makes running copies" '[["copy","running",256],["copy","running",256]]' "$(jq -c '[.[] | [.name, .state, .memory_mb]]' <<<"$copies")"
copy=$(jq -r '.[0].id' <<<"$copies")
check "a copy has the files" hello "$(call GET "/v1/sandboxes/$copy/files?path=/work/a%20b/c.txt")"
check "all copies have to fit" limit_reached "$(call POST "$one/fork" '{"count":2}')"
check "no copies are refused" invalid_count "$(call POST "$one/fork" '{"count":0}')"
for each in $(jq -r '.[].id' <<<"$copies"); do call DELETE "/v1/sandboxes/$each" >/dev/null; done
saved=$(json POST "$one/snapshot" '{"name":"ready"}')
same "a snapshot has these fields" '{"name":"ready","image":"default","cpus":2,"memory_mb":256,"internet":true,"allow_hosts":[]}' "$(jq -cS 'del(.id, .created_at)' <<<"$saved")"
same "snapshots are listed" "[$saved]" "$(json GET /v1/snapshots)"
snapshot=$(jq -r .id <<<"$saved")
copy=$(box "{\"snapshot\":\"$snapshot\"}")
check "a sandbox starts from it" hello "$(call GET "/v1/sandboxes/$copy/files?path=/work/a%20b/c.txt")"
check "a snapshot decides the size" invalid_snapshot "$(call POST /v1/sandboxes "{\"snapshot\":\"$snapshot\",\"cpus\":1}")"
call POST "$one/pause" >/dev/null
check "only so much can be saved" save_limit_reached "$(call POST "/v1/sandboxes/$copy/snapshot")"
check "a snapshot can be deleted" 204 "$(call DELETE "/v1/snapshots/$snapshot")"
check "then it's gone too" 404 "$(call GET "/v1/snapshots/$snapshot")"
call DELETE "$one" >/dev/null
call DELETE "/v1/sandboxes/$copy" >/dev/null

secret='{"host":"api.test.com","header":"X-Key","value":"hunter2"}'
limited=$(json POST /v1/sandboxes "{\"allow_hosts\":[\"*.pypi.org\"],\"secrets\":[$secret]}")
same "hosts and secrets are shown without the value" '[false,["*.pypi.org"],[{"host":"api.test.com","header":"X-Key"}]]' "$(jq -c '[.internet, .allow_hosts, .secrets]' <<<"$limited")"
call DELETE "/v1/sandboxes/$(jq -r .id <<<"$limited")" >/dev/null
for bad in '{"allow_hosts":["*"]}=invalid_host' '{"allow_hosts":["1.2.3.4"]}=invalid_host' '{"allow_hosts":["a.com"],"internet":true}=invalid_host' '{"secrets":[{"host":"a.com","header":"Host","value":"x"}]}=invalid_secret' '{"secrets":[{"host":"a.com","header":"X-Key"}]}=invalid_secret'; do
  check "${bad%=*} is refused" "${bad##*=}" "$(call POST /v1/sandboxes "${bad%=*}")"
done

stop; start
check "a restart marks it failed" failed "$(state crash)"
check "then it can be deleted" 204 "$(call DELETE /v1/sandboxes/crash)"
stop
if grep -q "$key" "$work/log"; then check "the key is not logged" absent present; else check "the key is not logged" absent absent; fi
exit "$failed"
