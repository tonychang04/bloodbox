#!/usr/bin/env bash
# Tests both SDKs against a bloodbox server with the fake backend. Works with either version of the server.
# Usage: sdk/test.sh path/to/bloodbox. Needs Python 3.10, Node.js 20, and port 8080 or PORT.
set -euo pipefail

server=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
port=${PORT:-8080}
export BLOODBOX_API_KEY=0123456789abcdef0123456789abcdef01234567 BLOODBOX_URL=http://127.0.0.1:$port
BLOODBOX_PORT=$port BLOODBOX_DB=$work/test.db BLOODBOX_BACKEND=fake BLOODBOX_MIN_FREE_MEMORY_MB=0 "$server" >"$work/log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; rm -rf "$work"' EXIT
for _ in $(seq 50); do curl -s -m 1 -o /dev/null "$BLOODBOX_URL/healthz" && break; sleep 0.1; done
kill -0 "$pid" || { cat "$work/log"; exit 1; }

cd "$here/python"
python3 -m unittest discover -s tests -t .
cd "$here/typescript"
[ -d node_modules ] || npm ci --ignore-scripts --no-audit --no-fund
npm test --silent
