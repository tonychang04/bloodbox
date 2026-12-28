# SDKs

Clients for bloodbox in Python and TypeScript, and an MCP server for AI agents. They have no dependencies,
and work with the Rust and the Blood version of the server.

They aren't on PyPI or npm yet, so install them from a copy of this repository. Set `BLOODBOX_API_KEY`, and
`BLOODBOX_URL` if the server isn't on this machine.

## Python

Needs Python 3.10 or newer. From the top folder of this repository:

```sh
python3 -m venv venv
. venv/bin/activate
pip install ./sdk/python
```

```python
from bloodbox import Bloodbox

with Bloodbox().create(name="demo") as sandbox:  # deleted at the end
    sandbox.write("/work/main.py", "print(6 * 7)")
    print(sandbox.run("python3 main.py").stdout)

    server = sandbox.start("python3 -m http.server 8000")
    print(sandbox.share(8000))
```

## TypeScript

Needs Node.js 20 or newer. From the top folder of this repository, build it once:

```sh
(cd sdk/typescript && npm ci)
```

Then add it to your own project with `npm install /path/to/bloodbox/sdk/typescript`.

```ts
import { Bloodbox } from "bloodbox";

const sandbox = await new Bloodbox().create({ name: "demo", timeout_minutes: 10 });
console.log((await sandbox.run("node -p '6 * 7'")).stdout);
const [copy] = await sandbox.fork();
await sandbox.delete();
```

## AI agents (MCP)

The Python package includes `bloodbox-mcp`. It lets an agent create sandboxes, run commands, edit files, start
servers and share them. Add it to your agent's settings:

```json
{
  "mcpServers": {
    "bloodbox": {
      "command": "/path/to/venv/bin/bloodbox-mcp",
      "env": { "BLOODBOX_URL": "http://127.0.0.1:8080", "BLOODBOX_API_KEY": "..." }
    }
  }
}
```

**The agent gets your admin key's access**, so it can use and delete every sandbox on that server.

## Test

`sdk/test.sh path/to/bloodbox` starts a server with the fake backend and tests both clients and the MCP server.

`sdk/real.sh` uses them with real sandboxes on a running server.
