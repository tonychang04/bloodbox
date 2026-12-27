#!/usr/bin/env bash
# Tests a running bloodbox server with real sandboxes. Deletes the sandboxes it creates.
#
#   BLOODBOX_API_KEY=... scripts/e2e.sh docker
#   sudo BLOODBOX_API_KEY=... scripts/e2e.sh firecracker   also checks isolation and crashes
#
# The server must allow 3 sandboxes and must have none. Needs curl and jq. Set BLOODBOX_CLI to the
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
fi

remove_created
check "every sandbox is gone" 0 "$(api GET /sandboxes | jq length)"
if [ "$backend" = firecracker ]; then
  check "no VM is left" "" "$(pgrep -x firecracker || true)"
  check "no disk is left" "" "$(ls /var/lib/bloodbox/vms)"
else
  check "no container is left" "" "$(docker ps -aq --filter label=bloodbox)"
fi
exit "$failed"
