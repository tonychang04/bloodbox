# Extend bloodbox

## Add an image

An image is a folder with a Dockerfile, so you can add any tools you like. The easiest way
is to start from the default image, which has everything a sandbox needs:

```dockerfile
# images/data/Dockerfile
FROM bloodbox:default
RUN python3 -m venv /home/sandbox/venv && /home/sandbox/venv/bin/pip install pandas
ENV PATH=/home/sandbox/venv/bin:$PATH
```

Build it:

```sh
# Docker backend
deploy/build-image.sh data images/data

# Firecracker backend
agent=rust/target/$(uname -m)-unknown-linux-musl/release/bloodbox-agent
sudo deploy/build-image.sh data images/data "$agent" /var/lib/bloodbox/images
```

With the Blood version, use `agent=bloodbox-agent`.

Then use it with `bloodbox create --image data`. No restart is needed. For bigger Firecracker
disks, put the size after `sudo`: `sudo DISK_MB=8192 deploy/build-image.sh ...`.

To start from another image, it needs `/bin/sh` and a user with ID 1000. Terminals need `setsid` from
`util-linux`. Its `ENTRYPOINT` and `CMD` are ignored, because the agent is the main program.
Firecracker also needs `tini`, `iproute2`, `mount`, `util-linux`, `hostname` and the usual core tools,
and its build tells you if one is missing.

## Add a backend

A backend starts and stops sandboxes. Implement `Orchestrator` from
[`orchestrator.rs`](../rust/server/src/orchestrator.rs):

| Function | Job |
|---|---|
| `start` | Start a sandbox, and return when its agent can be reached. Clean up if it fails. |
| `stop` | Stop it. Must succeed if it's already gone. |
| `list` | The IDs of everything that's running, so crashes and leftovers are noticed |
| `images` | The images a sandbox can start from |
| `connect` | Open a connection to the agent |

To support `allow_hosts` and `secrets`, implement `can_filter` and run `outbound::serve`. Pausing,
snapshots and forks are also optional. To offer them, also implement `can_save`, `pause`, `resume`,
`snapshot`, `saved` and `delete_saved`. Without them, those requests are answered with
`not_supported`.

Then add its name to the `match` in [`main.rs`](../rust/server/src/main.rs). Limits, overselling,
expiry, clean-up, commands, files, the API and the website work without changes.
[`docker.rs`](../rust/server/src/docker.rs) is a short example.

`scripts/e2e.sh` tests a running server that has room for five sandboxes and none yet:

```sh
BLOODBOX_API_KEY=... scripts/e2e.sh docker
```

For a new backend, start from the `docker` checks. Two of them only fit Docker: the number of CPUs, and
leftover containers at the end.

## Add something a sandbox can do

Commands and files go through the agent in each sandbox. To add an action:

1. Add it to `Request` and `Response` in [`protocol.rs`](../rust/agent/src/protocol.rs).
2. Handle it in the agent's [`lib.rs`](../rust/agent/src/lib.rs).
3. Add a function in [`sandboxes.rs`](../rust/server/src/sandboxes.rs), then a route in
   [`api.rs`](../rust/server/src/api.rs).

Firecracker images contain the agent, so rebuild them afterwards. Snapshots and paused sandboxes keep the
old agent, so the server should still understand its answers. Docker sandboxes use the binary from
`BLOODBOX_AGENT`, so rebuilding that is enough.

## Use the API

For Python, TypeScript and AI agents, there are [SDKs](../sdk/README.md).

Everything the website does is available over HTTP. Send
`Authorization: Bearer $BLOODBOX_API_KEY` with every request. Only `GET /healthz`, which shows that the
server is up, works without it.

| Action | Route | Body |
|---|---|---|
| Create | `POST /v1/sandboxes` | `name`, `image`, `cpus`, `memory_mb`, `timeout_minutes`, `internet`, all optional. Or `snapshot`, with `name` and `timeout_minutes`. Both can have `pause_on_timeout`, which pauses it instead of deleting it when its time is up, and [`allow_hosts` and `secrets`](#limit-internet-access). |
| List, get, delete | `GET /v1/sandboxes`, `GET` or `DELETE /v1/sandboxes/{id}` | |
| Run a command | `POST /v1/sandboxes/{id}/exec` | `command`, and optionally `env`, `cwd`, `timeout_seconds` |
| Start a background program | `POST /v1/sandboxes/{id}/processes` | `command`, and optionally `env`, `cwd` |
| List background programs | `GET /v1/sandboxes/{id}/processes` | |
| Read its output | `GET /v1/sandboxes/{id}/processes/{n}?offset=0&wait_seconds=20` | Ask again with `next_offset` |
| Follow its output until it ends | `GET /v1/sandboxes/{id}/processes/{n}/follow` | |
| Stop it | `DELETE /v1/sandboxes/{id}/processes/{n}` | |
| Open a terminal | `GET /v1/sandboxes/{id}/terminal?cols=80&rows=24` | [A WebSocket](#terminals) |
| Share a port | `POST /v1/sandboxes/{id}/ports` | `port`. Answers with a secret `url`. |
| List or remove links | `GET /v1/sandboxes/{id}/ports`, `DELETE /v1/sandboxes/{id}/ports/{port}` | |
| Read or write a file | `GET` or `PUT /v1/sandboxes/{id}/files?path=/...` | The file, up to 5 MB |
| List a folder | `GET /v1/sandboxes/{id}/files/list?path=/...` | |
| Keep it for at least this long from now | `POST /v1/sandboxes/{id}/extend` | `timeout_minutes` |
| Pause | `POST /v1/sandboxes/{id}/pause` | |
| Resume | `POST /v1/sandboxes/{id}/resume` | `timeout_minutes`, optional |
| Copy a running sandbox | `POST /v1/sandboxes/{id}/fork` | `count`, `name`, `timeout_minutes`, all optional |
| Save a snapshot | `POST /v1/sandboxes/{id}/snapshot` | `name`, optional |
| List, get, delete snapshots | `GET /v1/snapshots`, `GET` or `DELETE /v1/snapshots/{id}` | |
| Images, limits and use | `GET /v1/server` | |

Errors look like `{"code": "no_capacity", "message": "..."}`. Codes stay the same, but messages can
change. `interrupted` means that the sandbox was copied or saved while your request ran, which cuts its
connections. A command may still have run, so check before you send it again.

### Limit internet access

This sandbox can only reach PyPI, and can use an API without seeing its key:

```json
{
  "allow_hosts": ["pypi.org", "files.pythonhosted.org"],
  "secrets": [{"host": "api.openai.com", "header": "Authorization", "value": "Bearer sk-..."}]
}
```

In the sandbox, use `http://127.0.0.1:3128/api.openai.com/v1` as the address of that API. `*.example.com`
allows everything below `example.com`, but not `example.com` itself. This needs the Firecracker backend.

### Terminals

Binary messages carry what is typed and shown. Send the size as text when it changes:
`{"cols":100,"rows":30}`. When the shell ends, the server closes the connection with a reason like
`exit code 0`.
