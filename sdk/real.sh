#!/usr/bin/env bash
# Uses both SDKs and the MCP server with a real sandbox each. Needs a running server, BLOODBOX_API_KEY,
# Python 3.10 and Node.js 20.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)

cd "$here/python"
python3 - <<'PYTHON'
import json, subprocess, sys
from bloodbox import Bloodbox

with Bloodbox().create(name="python-sdk") as sandbox:
    sandbox.write("/work/main.py", "import os; print(6 * int(os.environ['N']))")
    assert sandbox.run("python3 main.py", env={"N": "7"}).stdout == "42\n"
    failed = sandbox.run("echo oops >&2; exit 3")
    assert (failed.stderr, failed.exit_code) == ("oops\n", 3)
    assert sandbox.run("sleep 30", timeout_seconds=1).timed_out
    program = sandbox.start("for i in 1 2 3; do echo $i; sleep 0.2; done")
    assert "".join(sandbox.follow(program)) == "1\n2\n3\n"
    endless = sandbox.start("sleep 1000")
    assert not sandbox.stop(endless).running

    asked = [{"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "run_command", "arguments": {"sandbox_id": sandbox.id, "command": "cat main.py | wc -l; id -u"}}}]
    done = subprocess.run([sys.executable, "-m", "bloodbox.mcp"], input="\n".join(map(json.dumps, asked)) + "\n",
                          capture_output=True, text=True, check=True)
    result = json.loads(json.loads(done.stdout)["result"]["content"][0]["text"])
    assert result["stdout"] == "0\n1000\n", result
print("ok    Python SDK and MCP server")
PYTHON

cd "$here/typescript"
[ -d node_modules ] || npm ci --ignore-scripts --no-audit --no-fund
npm run --silent build
node --input-type=module - <<'JAVASCRIPT'
import assert from "node:assert/strict";
import { Bloodbox } from "./dist/src/index.js";

const sandbox = await new Bloodbox().create({ name: "typescript-sdk" });
try {
  await sandbox.write("/work/main.py", "print(6 * 7)");
  assert.equal((await sandbox.run("python3 main.py")).stdout, "42\n");
  const program = await sandbox.start("for i in 1 2 3; do echo $i; sleep 0.2; done");
  let output = "";
  for await (const part of sandbox.follow(program.id)) output += part;
  assert.equal(output, "1\n2\n3\n");
} finally {
  await sandbox.delete();
}
console.log("ok    TypeScript SDK");
JAVASCRIPT
