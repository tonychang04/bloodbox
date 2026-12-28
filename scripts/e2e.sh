#!/usr/bin/env bash
# Tests a running bloodbox server with real sandboxes. Deletes the sandboxes it creates.
#
#   BLOODBOX_API_KEY=... scripts/e2e.sh docker
#   sudo BLOODBOX_API_KEY=... scripts/e2e.sh firecracker   also checks isolation and crashes
#
# The server must allow 5 sandboxes and must have none. Needs curl and jq. Set BLOODBOX_CLI to the
# bloodbox binary to test the command line too.
set -euo pipefail

backend=${1:?usage: e2e.sh docker|firecracker}
url=${BLOODBOX_URL:-http://127.0.0.1:8080}
failed=0

check() { # name, wanted, got
  if [ "$2" = "$3" ]; then echo "ok    $1"; else echo "FAIL  $1: wanted '$2', got '$3'"; failed=1; fi
}
api() { # method, path, curl options
  curl -sS -m 90 -X "$1" -H "Authorization: Bearer $BLOODBOX_API_KEY" "${@:3}" "$url/v1$2"
}
status() { api "$@" -o /dev/null -w '%{http_code}'; }
create() { # JSON; prints the ID
  local made
  made=$(api POST /sandboxes -d "$1")
  jq -er .id <<<"$made" | tee -a "$work/created" || { echo "create failed: $made" >&2; exit 1; }
}
run() { # ID, command; prints stdout, then the exit code
  api POST "/sandboxes/$1/exec" -d "$(jq -n --arg command "$2" '{$command, timeout_seconds: 30}')" |
    jq -r 'if .code then . else .stdout + "exit \(.exit_code)" end'
}
state() { api GET "/sandboxes/$1" | jq -r '.state // .code'; }
wait_for() { # ID, state
  for _ in $(seq 40); do [ "$(state "$1")" = "$2" ] && break; sleep 1; done
  state "$1"
}
remove_created() {
  while read -r id; do status DELETE "/sandboxes/$id" >/dev/null; done <"$work/created"
}
clean_up() {
  remove_created
  if [ -n "${web:-}" ]; then kill "$web" 2>/dev/null || true; fi
  rm -rf "$work"
}

[ "$(api GET /sandboxes | jq length)" = 0 ] || { echo "the server already has sandboxes" >&2; exit 1; }
work=$(mktemp -d)
touch "$work/created"
trap clean_up EXIT

started=$(date +%s%N)
first=$(create '{"name":"first"}')
echo "      the first sandbox was ready after $((($(date +%s%N) - started) / 1000000)) ms"
second=$(create '{"name":"second"}')

check "a command runs" $'hello\nexit 0' "$(run "$first" 'echo hello')"
check "an exit code is returned" "exit 3" "$(run "$first" 'exit 3')"
check "Python works" $'42\nexit 0' "$(run "$first" 'python3 -c "print(6 * 7)"')"
check "the image's settings are used" $'/home/sandbox /work\nexit 0' "$(run "$first" 'echo "$HOME $(pwd)"')"
check "commands don't run as root" $'1000\nexit 0' "$(run "$first" 'id -u')"
check "a sandbox has one CPU" $'1\nexit 0' "$(run "$first" "$([ "$backend" = docker ] && echo 'cut -d" " -f1 /sys/fs/cgroup/cpu.max | xargs -I{} expr {} / 100000' || echo nproc)")"
check "a slow command is stopped" true "$(api POST "/sandboxes/$first/exec" -d '{"command":"sleep 30","timeout_seconds":1}' | jq .timed_out)"

run "$first" 'mkfifo /work/pipe' >/dev/null
check "a named pipe can't be read" invalid_request "$(api GET "/sandboxes/$first/files?path=/work/pipe" | jq -r .code)"
api POST "/sandboxes/$first/exec" -d '{"command":"timeout 60 sleep 61","timeout_seconds":1}' >/dev/null
check "and so is everything it started" "exit 1" "$(run "$first" 'pgrep -f "sleep 6[1]"')"

head -c 3000000 /dev/urandom >"$work/file"
check "a file can be written" 204 "$(status PUT "/sandboxes/$first/files?path=/work/data/file" --data-binary "@$work/file")"
check "the file is read back unchanged" "$(sha256sum <"$work/file")" "$(api GET "/sandboxes/$first/files?path=/work/data/file" | sha256sum)"
check "files are listed" 3000000 "$(api GET "/sandboxes/$first/files/list?path=/work/data" | jq '.[0].bytes')"
check "a system file can't be changed" invalid_request "$(api PUT "/sandboxes/$first/files?path=/etc/passwd" -d x | jq -r .code)"
check "sandboxes don't share files" 404 "$(status GET "/sandboxes/$second/files?path=/work/data/file")"

if [ -n "${BLOODBOX_CLI:-}" ]; then
  export BLOODBOX_URL=$url BLOODBOX_API_KEY
  cli=$("$BLOODBOX_CLI" create --name cli --memory 256)
  echo "$cli" >>"$work/created"
  check "the command line runs commands" "a  b" "$("$BLOODBOX_CLI" exec -e "X=a  b" "$cli" printenv X)"
  code=0; "$BLOODBOX_CLI" exec "$cli" 'exit 7' || code=$?
  check "and passes on exit codes" 7 "$code"
  "$BLOODBOX_CLI" cp "$work/file" "$cli:/work/copy"
  check "and copies files both ways" "$(sha256sum <"$work/file")" "$("$BLOODBOX_CLI" cp "$cli:/work/copy" - | sha256sum)"
  "$BLOODBOX_CLI" rm "$cli"
  check "and deletes" 404 "$(status GET "/sandboxes/$cli")"
fi

# Background programs, shared ports and terminals work the same with every backend.
server=$(api POST "/sandboxes/$first/processes" -d '{"command":"echo started; exec python3 -um http.server 8000"}' | jq .id)
output() { api GET "/sandboxes/$first/processes/$1?wait_seconds=10&offset=${2:-0}" | jq -r .output; }
check "a background program starts" started "$(output "$server" | head -1)"
link=$(api POST "/sandboxes/$first/ports" -d '{"port":8000}' | jq -r .url)
page() { curl -s -m 20 -o /dev/null -w '%{http_code}' -H "Host: ${link#http://}" "$url/"; }
for _ in $(seq 20); do [ "$(page)" = 200 ] && break; sleep 0.5; done
check "its web page opens with the link" 200 "$(page)"
check "and not with another one" 404 "$(curl -s -m 20 -o /dev/null -w '%{http_code}' -H "Host: x${link#http://?}" "$url/")"
check "its output goes on" yes "$(output "$server" 8 | grep -q 'GET / HTTP' && echo yes)"
api DELETE "/sandboxes/$first/processes/$server" >/dev/null
check "it can be stopped" 502 "$(page)"
check "and is listed as ended" false "$(api GET "/sandboxes/$first/processes" | jq '.[0].running')"
api DELETE "/sandboxes/$first/ports/8000"
check "a removed link doesn't work" 404 "$(page)"
if [ -n "${BLOODBOX_CLI:-}" ]; then
  # `script` gives the command a terminal. Ctrl-C has to reach the program in the sandbox.
  code=0
  { sleep 3; printf 'tty; sleep 60\r'; sleep 2; printf '\003'; sleep 1; printf 'stty size; exit 9\r'; sleep 3; } |
    timeout 30 script -qec "stty cols 101 rows 31; '$BLOODBOX_CLI' shell $first" /dev/null >"$work/shell" || code=$?
  check "the shell passes on its exit code" 9 "$code"
  check "it is a real terminal" yes "$(grep -q '/dev/pts/[0-9]' "$work/shell" && echo yes)"
  check "it knows its size" yes "$(grep -q '31 101' "$work/shell" && echo yes)"
  id=$("$BLOODBOX_CLI" start "$first" 'echo one; sleep 1; echo two')
  check "the command line follows a program" "one two" "$("$BLOODBOX_CLI" logs -f "$first" "$id" | xargs)"
fi

reach() { run "$1" "curl -s -m 5 -o /dev/null $2 && echo reached || echo blocked" | head -1; }
check "a sandbox can reach the internet" reached "$(reach "$first" https://example.com)"
offline=$(create '{"name":"offline","internet":false}')
check "a sandbox without internet can't" blocked "$(reach "$offline" https://example.com)"
check "it still runs commands" $'hi\nexit 0' "$(run "$offline" 'echo hi')"
check "deleting it works" 204 "$(status DELETE "/sandboxes/$offline")"

if [ "$backend" = firecracker ]; then
  address() { run "$1" "ip -4 -o addr show eth0 | awk '{print \$4}' | cut -d/ -f1" | head -1; }
  # The runner itself answers here, so a block is really the firewall's work.
  mkdir "$work/empty"
  python3 -m http.server 9123 --bind 0.0.0.0 --directory "$work/empty" >/dev/null 2>&1 &
  web=$!
  sleep 1
  gateway=$(address "$first" | awk -F. '{print $1"."$2"."$3"."$4-1}')
  own=$(ip route get 1.1.1.1 | grep -oP 'src \K\S+')
  check "the test web server works" 200 "$(curl -s -m 5 -o /dev/null -w '%{http_code}' "http://$gateway:9123/")"
  check "a sandbox can't reach the server" blocked "$(reach "$first" "http://$gateway:9123/")"
  check "nor through its other address" blocked "$(reach "$first" "http://$own:9123/")"
  kill "$web"
  web=
  check "a sandbox can't reach cloud metadata" blocked "$(reach "$first" http://169.254.169.254/)"
  run "$second" 'nohup python3 -m http.server 9124 >/dev/null 2>&1 & sleep 1' >/dev/null
  check "a sandbox can reach itself" reached "$(reach "$second" "http://$(address "$second"):9124/")"
  check "sandboxes can't reach each other" blocked "$(reach "$first" "http://$(address "$second"):9124/")"

  base=$(create '{"name":"base","memory_mb":256}')
  # This program only exists in memory, so it shows whether memory really survives.
  run "$base" "cat >count.py <<'CODE'
import http.server
class Count(http.server.BaseHTTPRequestHandler):
    seen = 0
    def do_GET(self):
        Count.seen += 1
        self.send_response(200); self.end_headers(); self.wfile.write(str(Count.seen).encode())
http.server.HTTPServer(('127.0.0.1', 9125), Count).serve_forever()
CODE
nohup python3 count.py >/dev/null 2>&1 & sleep 1" >/dev/null
  count() { run "$1" 'curl -s -m 5 http://127.0.0.1:9125/; echo' | head -1; }
  clock() { local ahead; ahead=$(($(run "$1" 'date +%s' | head -1) - $(date +%s))); [ "${ahead#-}" -le 2 ] && echo right || echo "$ahead s off"; }
  vms() { pgrep -xc firecracker || true; }
  loop=$(api POST "/sandboxes/$base/processes" -d '{"command":"while sleep 1; do echo tick; done"}' | jq .id)
  check "a program counts in memory" 1 "$(count "$base")"
  before=$(vms)
  started=$(date +%s%N)
  check "a sandbox can be paused" paused "$(api POST "/sandboxes/$base/pause" | jq -r '.state // .message')"
  echo "      pausing took $((($(date +%s%N) - started) / 1000000)) ms"
  check "its VM is gone" $((before - 1)) "$(vms)"
  check "commands are refused while it's paused" paused "$(run "$base" 'true' | jq -r .code)"
  sleep 5 # Long enough to see a clock that stood still.
  # Takes the old network slot, so the sandbox has to move to another one.
  other=$(create '{"name":"other","memory_mb":128}')
  started=$(date +%s%N)
  check "and resumed" running "$(api POST "/sandboxes/$base/resume" | jq -r '.state // .message')"
  echo "      resuming took $((($(date +%s%N) - started) / 1000000)) ms"
  slowest=0 resumed=0
  for _ in $(seq 10); do
    api POST "/sandboxes/$base/pause" >/dev/null
    started=$(date +%s%N)
    [ "$(api POST "/sandboxes/$base/resume" | jq -r .state)" = running ] && resumed=$((resumed + 1))
    took=$((($(date +%s%N) - started) / 1000000))
    if [ "$took" -gt "$slowest" ]; then slowest=$took; fi
  done
  check "ten more pauses all resume" 10 "$resumed"
  check "none of them is slow ($slowest ms)" yes "$([ "$slowest" -lt 4000 ] && echo yes || echo no)"
  check "its program goes on" 2 "$(count "$base")"
  at=$(api GET "/sandboxes/$base/processes/$loop" | jq .next_offset)
  check "a background program goes on too" tick "$(api GET "/sandboxes/$base/processes/$loop?wait_seconds=10&offset=$at" | jq -r .output | head -1)"
  check "its clock is right" right "$(clock "$base")"
  check "it can reach the internet" reached "$(reach "$base" https://example.com)"
  check "it has a new address" different "$([ "$(address "$base")" = "$(address "$other")" ] && echo same || echo different)"
  check "it still can't reach the server" blocked "$(reach "$base" "http://$own:22/")"
  status DELETE "/sandboxes/$other" >/dev/null

  copies=$(api POST "/sandboxes/$base/fork" -d '{"count":2}')
  jq -r '.[].id' <<<"$copies" >>"$work/created" || { echo "fork failed: $copies" >&2; exit 1; }
  one=$(jq -r '.[0].id' <<<"$copies")
  two=$(jq -r '.[1].id' <<<"$copies")
  check "a fork has the running program" "3 3" "$(count "$one") $(count "$two")"
  check "the original goes on" 3 "$(count "$base")"
  run "$one" 'echo one >only-here' >/dev/null
  check "forks don't share files" "exit 1" "$(run "$two" 'test -e only-here')"
  check "forks can reach the internet" "reached reached" "$(reach "$one" https://example.com) $(reach "$two" https://example.com)"
  check "forks can't reach each other" blocked "$(reach "$one" "http://$(address "$two"):9125/")"
  random() { run "$1" 'head -c 16 /dev/urandom | od -An -tx1' | head -1; }
  check "forks have their own random numbers" different "$([ "$(random "$one")" = "$(random "$two")" ] && echo same || echo different)"
  for id in "$one" "$two"; do status DELETE "/sandboxes/$id" >/dev/null; done

  snapshot=$(api POST "/sandboxes/$base/snapshot" -d '{"name":"ready"}' | jq -r '.id // .message')
  copy=$(create "{\"snapshot\":\"$snapshot\"}")
  check "a sandbox starts from a snapshot" 4 "$(count "$copy")"
  check "deleting the snapshot works" 204 "$(status DELETE "/snapshots/$snapshot")"
  check "and doesn't break the sandbox" 5 "$(count "$copy")"
  check "a sandbox from a snapshot can be paused too" paused "$(api POST "/sandboxes/$copy/pause" | jq -r '.state // .message')"
  api POST "/sandboxes/$copy/resume" >/dev/null
  check "and resumed again" 6 "$(count "$copy")"
  status DELETE "/sandboxes/$copy" >/dev/null
  # Stays paused while the server restarts below.
  api POST "/sandboxes/$base/pause" >/dev/null

  limited=$(create '{"memory_mb":256,"allow_hosts":["example.com","*.cloudflare.com"],"secrets":[{"host":"www.cloudflare.com","header":"User-Agent","value":"e2e-secret"}]}')
  check "other sandboxes can use the proxy's port" "exit 0" "$(run "$first" 'timeout 2 python3 -m http.server 3128 >/dev/null 2>&1; [ $? = 124 ]')"
  check "a limited sandbox reaches an allowed host" reached "$(reach "$limited" https://example.com)"
  check "but no other host" blocked "$(reach "$limited" "-f https://www.wikipedia.org")"
  check "not even without the proxy" blocked "$(reach "$limited" "--noproxy '*' https://1.1.1.1")"
  check "it has no network device" "exit 1" "$(run "$limited" 'test -e /sys/class/net/eth0')"
  # This page shows the User-Agent that it got, so it proves that the proxy added the secret one.
  agent() { run "$limited" "curl -s -m 20 -A mine $1/cdn-cgi/trace | grep uag=" | head -1; }
  check "without a secret, a program sends its own header" uag=mine "$(agent https://www.cloudflare.com)"
  check "the proxy adds the secret one" uag=e2e-secret "$(agent http://127.0.0.1:3128/www.cloudflare.com)"
  check "the sandbox can't find it" "exit 1" "$(run "$limited" "env | grep e2e-secret")"
  check "the API doesn't show it" 0 "$(api GET "/sandboxes/$limited" | grep -c e2e-secret || true)"
  check "its proxy can't be shared" invalid_port "$(api POST "/sandboxes/$limited/ports" -d '{"port":3128}' | jq -r .code)"
  api POST "/sandboxes/$limited/pause" >/dev/null
  api POST "/sandboxes/$limited/resume" >/dev/null
  check "the limits stay after a pause" "reached blocked" "$(reach "$limited" https://example.com) $(reach "$limited" "-f https://www.wikipedia.org")"
  check "and so does the secret" uag=e2e-secret "$(agent http://127.0.0.1:3128/www.cloudflare.com)"
  status DELETE "/sandboxes/$limited" >/dev/null

  limits=$(api GET /server)
  real=$(sed -n 's/^BLOODBOX_MEMORY_MB=//p' /etc/bloodbox/bloodbox.env)
  if [ -n "$real" ]; then
    third=$(create "{\"memory_mb\":$(jq '.limits.memory_mb - .used.memory_mb' <<<"$limits")}")
    check "memory is oversold" true "$(api GET /server | jq ".used.memory_mb > $real")"
    check "but only up to the limit" no_capacity "$(api POST /sandboxes -d '{"memory_mb":128}' | jq -r .code)"
    check "an oversold sandbox works" $'ok\nexit 0' "$(run "$third" 'echo ok')"
    status DELETE "/sandboxes/$third" >/dev/null
  fi

  pkill -KILL -f "firecracker.*$second"
  check "a crashed VM is noticed" failed "$(wait_for "$second" failed)"
  systemctl restart bloodbox
  for _ in $(seq 50); do curl -fs -o /dev/null "$url/healthz" && break; sleep 0.2; done
  check "a restart stops running sandboxes" failed "$(state "$first")"
  check "but not paused ones" paused "$(state "$base")"
  api POST "/sandboxes/$base/resume" >/dev/null
  check "their programs go on after a restart" 4 "$(count "$base")"

  # Two with one minute, but only one of them is kept.
  kept=$(create '{"memory_mb":256,"timeout_minutes":1,"pause_on_timeout":true}')
  lost=$(create '{"memory_mb":256,"timeout_minutes":1}')
  run "$kept" 'echo precious > work.txt' >/dev/null
  sleep 45
  check "a sandbox can be paused when its time is up" paused "$(wait_for "$kept" paused)"
  check "others are deleted" not_found "$(wait_for "$lost" not_found)"
  api POST "/sandboxes/$kept/resume" >/dev/null
  check "nothing in it is lost" $'precious\nexit 0' "$(run "$kept" 'cat work.txt')"
fi

remove_created
check "every sandbox is gone" 0 "$(api GET /sandboxes | jq length)"
if [ "$backend" = firecracker ]; then
  check "no VM is left" "" "$(pgrep -x firecracker || true)"
  check "no disk is left" "" "$(find /var/lib/bloodbox/vms /var/lib/bloodbox/saved -mindepth 1)"
else
  check "no container is left" "" "$(docker ps -aq --filter label=bloodbox)"
fi
exit "$failed"
