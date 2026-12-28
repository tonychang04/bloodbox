#!/usr/bin/env bash
# Runs the commands from README.md, docs/ and sdk/README.md exactly as they are written there, so the guides can't
# become wrong unnoticed. Installs bloodbox and removes it again.
#
#   scripts/test-docs.sh rust|blood
#
# ONLY RUN THIS ON A MACHINE THAT YOU CAN THROW AWAY. Needs Ubuntu 24.04 with KVM, sudo, Python and Node.js.
# Works in a new temporary folder.
set -euo pipefail

version=${1:?usage: test-docs.sh rust|blood}
docs=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
url=http://127.0.0.1:8080

# Prints the first code block below a heading.
block() { # file, heading, language
  awk -v heading="$2" -v start="\`\`\`${3:-sh}" '
    /^```/ {
      if (wanted) exit
      # A comment in another block can look like a heading.
      other = !other
      if (other && found && $0 == start) wanted = 1
      next
    }
    wanted
    !other && /^#+ / { found = ($0 == heading) }
  ' "$docs/$1" | grep . || { echo "no code below \"$2\" in $1" >&2; exit 1; }
}
follow() { # name, folder, commands; prints what they print
  echo "== $1" >&2
  (cd "$2" && bash -euo pipefail -c "$3")
}
check() { # name, wanted, got
  if [ "$2" != "$3" ]; then echo "FAIL  $1: wanted '$2', got '$3'"; exit 1; fi
  echo "ok    $1"
}
# These blocks end with a server that keeps running.
start() { # name, folder, commands
  echo "== $1"
  (cd "$2" && exec setsid bash -euo pipefail -c "$3") >"$work/server.log" 2>&1 &
  server=$!
  for _ in $(seq 600); do
    if curl -fs -m 1 -o /dev/null "$url/healthz"; then return; fi
    kill -0 "$server" 2>/dev/null || break
    sleep 1
  done
  cat "$work/server.log"
  exit 1
}
stop() { kill -- "-$server"; wait "$server" 2>/dev/null || true; }

if [ "$version" = rust ]; then
  install='## Install' readme='## Try it' docker='## Without KVM' agent=
else
  install='### Install the Blood version' readme='## Two languages' docker='## Without KVM' agent='agent=bloodbox-agent'
fi

mkdir "$work/readme" "$work/server" "$work/app"
start "README: $readme" "$work/readme" "$(block README.md "$readme")"
key=$(grep -xE '[0-9a-f]{64}' "$work/server.log")
check "the website works" 200 "$(curl -s -o /dev/null -w '%{http_code}' "$url/")"
check "the printed key signs in" "303 $url/app" \
  "$(curl -s -o /dev/null -w '%{http_code} %{redirect_url}' -H "Origin: $url" -d "key=$key" "$url/login")"
stop

# One of the two versions also tries this step.
if [ "$version" = blood ]; then
  follow "Deploy guide: Make copying faster" "$HOME" "$(block docs/DEPLOY.md '### Make copying faster')"
  check "bloodbox has its own XFS disk" xfs "$(findmnt -no FSTYPE /var/lib/bloodbox)"
fi
follow "Deploy guide: $install" "$work/server" "$(block docs/DEPLOY.md "$install")"
repo=$work/server/bloodbox
printed=$(follow 'Deploy guide: Try it' "$HOME" "$(block docs/DEPLOY.md '### Try it')")
check "the deploy guide's example works" 42 "$printed"

echo "== Extending: Add an image"
mkdir "$repo/images/data"
block docs/EXTENDING.md '## Add an image' dockerfile >"$repo/images/data/Dockerfile"
commands=$(block docs/EXTENDING.md '## Add an image' | sed '1,/^# Firecracker/d')
if [ -n "$agent" ]; then commands=$(sed "s|^agent=.*|$agent|" <<<"$commands"); fi
follow "for Firecracker" "$repo" "$commands"
BLOODBOX_API_KEY=$(sudo sed -n 's/^BLOODBOX_API_KEY=//p' /etc/bloodbox/bloodbox.env)
export BLOODBOX_API_KEY
id=$(bloodbox create --image data)
check "the new image works" 3 "$(bloodbox exec "$id" python -c 'import pandas; print(len(pandas.Series([1, 2, 3])))')"
bloodbox rm "$id"

example=$(block sdk/README.md '## Python' python)
follow "SDK: Python" "$repo" "$(block sdk/README.md '## Python')"
# Assigning first makes a failure count, even if it comes after the right output.
printed=$("$repo/venv/bin/python" -c "$example")
check "the Python example works" 42 "$(head -1 <<<"$printed")"
check "the MCP server starts" '{"jsonrpc": "2.0", "id": 1, "result": {}}' \
  "$("$repo/venv/bin/bloodbox-mcp" <<<'{"jsonrpc":"2.0","id":1,"method":"ping"}')"
follow "SDK: TypeScript" "$repo" "$(block sdk/README.md '## TypeScript')"
block sdk/README.md '## TypeScript' ts >"$work/app/example.mjs"
(cd "$work/app" && npm init -y >/dev/null && npm install --silent "$repo/sdk/typescript")
printed=$(cd "$work/app" && node example.mjs)
check "the TypeScript example works" 42 "$(head -1 <<<"$printed")"
for id in $(bloodbox ls | tail -n +2 | cut -d' ' -f1); do bloodbox rm "$id"; done

if [ "$version" = blood ]; then
  sudo systemctl restart bloodbox
  sleep 2
  check "it starts again with its own disk" active "$(systemctl is-active bloodbox)"
  sudo systemctl stop bloodbox && sudo umount /var/lib/bloodbox
fi
follow "Deploy guide: remove bloodbox" "$HOME" "$(block docs/DEPLOY.md '## Look after it')"
for path in /etc/bloodbox /var/lib/bloodbox /usr/local/bin/bloodbox; do
  check "$path is gone" gone "$([ -e "$path" ] && echo there || echo gone)"
done

# The guide has one block for each version here.
echo "== Deploy guide: $docker"
if [ "$version" = blood ]; then
  commands=$(awk '/^For the Blood version, build it/ { on = 1 } on && /^```sh$/ { inside = 1; next } inside && /^```$/ { exit } inside' "$docs/docs/DEPLOY.md")
  binary=$repo/bloodbox-server
else
  commands=$(block docs/DEPLOY.md "$docker")
  binary=$repo/rust/target/release/bloodbox
fi
# The guide doesn't print this key, so this does.
start "with Docker" "$repo" "$(sed 's/^export BLOODBOX_AGENT=/echo "$BLOODBOX_API_KEY"; &/' <<<"$commands")"
BLOODBOX_API_KEY=$(grep -xE '[0-9a-f]{64}' "$work/server.log" | head -1)
id=$("$binary" create --name docker)
check "a Docker sandbox works" 42 "$("$binary" exec "$id" python3 -c 'print(6 * 7)')"
"$binary" rm "$id"
stop
check "nothing is left in the repository" "?? images/data/" "$(git -C "$repo" status --porcelain)"
echo "Every command in the guides works with the $version version."
