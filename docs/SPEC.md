# Bloodbox v0.1 spec

Status: accepted on 2026-12-27. This is a proof of concept, not a production service.

This describes what v0.1 will do. [Delivery](#9-delivery) shows which PR adds each part.

## 1. Goal

A small open source sandbox that you host yourself. An AI agent or a person gets a private
Linux microVM, runs code in it, and deletes it.

The project also tests two things:

- how Blood compares with Rust for the same system
- what seven AI code reviewers catch, miss or get wrong on the same PRs

## 2. Decisions

| Question | Decision |
|---|---|
| Language | The same system twice: in Blood (`blood/`) and in Rust (`rust/`). `scripts/contract.sh` checks that both behave the same. |
| Host | One separate Linux server with KVM. It holds all the microVMs. |
| Internet in sandboxes | On, with the limits in [Network](#6-network) |
| Users | One admin with one API key |
| Website | A public landing page and a private control panel |
| Isolation | One Firecracker microVM per sandbox |

If Blood can't do something we need, we write down the gap. We don't quietly call Rust from the Blood
version.

**Not written by us:** Firecracker, the Linux kernel, the base image's packages, SQLite's query
language, and small setup and CI files. The Blood version uses Blood's own SQLite engine, `bsqlite`.

## 3. Architecture

```
Browser / CLI / agent
        | HTTP + API key
+-------v-------- Linux server with KVM -------------+
| Control plane + website --> SQLite file            |
|        | private Unix socket                       |
| Orchestrator --> Firecracker --> microVM 1..5      |
|                                   `- guest agent   |
+----------------------------------------------------+
```

| Part | Job |
|---|---|
| Control plane | API, key check, limits and sandbox records |
| Website | Landing page and control panel. HTML is made on the server, with no JavaScript. |
| Orchestrator | Starts, stops and cleans up microVMs. The only part that can touch KVM or the network setup. |
| Guest agent | Runs commands and handles files inside each microVM, over vsock |
| CLI | The same actions as the API, from a terminal |

The control plane and orchestrator are separate processes. The one that faces the web can't
control VMs directly. The control plane reaches the orchestrator through an interface (a `service` in
Blood, a trait in Rust), so tests can replace it with a fake.

## 4. API

Every route except `/healthz` and the landing page needs `Authorization: Bearer <key>`. The
control panel signs in with the same key and gets a signed session cookie.

| Action | Route | Success |
|---|---|---|
| Health | `GET /healthz` | 200 |
| Create | `POST /v1/sandboxes` | 201 |
| List | `GET /v1/sandboxes` | 200 |
| Get | `GET /v1/sandboxes/{id}` | 200 |
| Delete | `DELETE /v1/sandboxes/{id}` | 204, also if it's already gone |
| Run a command | `POST /v1/sandboxes/{id}/exec` | 200 with stdout, stderr and exit code |
| Read a file | `GET /v1/sandboxes/{id}/files?path=...` | 200 |
| Write a file | `PUT /v1/sandboxes/{id}/files?path=...` | 204 |

Create takes an optional `name` (1 to 40 lowercase letters, digits or hyphens; an empty name counts
as no name) and an optional `timeout_minutes`.

Errors are JSON with a stable code and a readable message:

| Status | When |
|---|---|
| 400 | The request is invalid |
| 401 | The key is missing or wrong |
| 404 | The sandbox doesn't exist |
| 409 | The sandbox limit is reached, or the sandbox isn't in the right state |
| 502 | The orchestrator failed |

### States

`starting -> running -> stopping -> deleted`

A sandbox that can't start becomes `failed`. The record is saved as `starting` before the VM
starts, so a crash can't leave a VM that nobody knows about. Deleting removes the record. A sandbox
that is still `starting` can't be deleted yet (409). When the server starts, it marks sandboxes left in
`starting` by a crash as `failed`, so they can be deleted.

## 5. Limits

| Limit | Default | Maximum |
|---|---|---|
| Sandboxes at once | 5 | 5 |
| CPU per sandbox | 1 | 1 |
| Memory per sandbox | 512 MB | 512 MB |
| Disk per sandbox | 1 GB | 1 GB |
| Lifetime | 30 minutes | 24 hours |
| Command time | 60 seconds | 10 minutes |
| Command output | 1 MB each for stdout and stderr | Same |
| File size | 5 MB | 5 MB |

The server needs at least 4 CPUs, 8 GB of memory and 20 GB of free disk.

## 6. Network

Sandboxes can reach the internet, so `pip install` and `git clone` work. Because they run
untrusted code:

- Each microVM has its own network interface. Sandboxes can't reach each other.
- They can't reach the server itself, private address ranges or cloud metadata addresses such as
  `169.254.169.254`.
- Outgoing email (port 25) is blocked.
- Bandwidth and new connections are limited per sandbox.
- Nothing on the internet can connect in to a sandbox.

## 7. Security

- The API key comes from an environment variable. It is at least 32 characters, is compared in
  constant time and is never logged.
- The server won't start without a key.
- The control plane listens on `127.0.0.1` only. Caddy or nginx handles TLS in front of it,
  because Blood's own TLS is unaudited.
- Firecracker runs through its jailer, as its own user.
- Commands run as a normal user inside the microVM.
- Control panel forms are protected against cross-site requests.

Blood is early pre-alpha and its ownership checker has known gaps. Don't use bloodbox for anything
that matters.

## 8. Failures

| Failure | What happens |
|---|---|
| A VM won't start | The sandbox becomes `failed` and its files are removed |
| A delete fails | The record stays, and deleting again is safe |
| The server restarts | The orchestrator compares records with running VMs and removes leftovers |
| A sandbox expires | It is deleted like any other |
| Disk or memory is full | New sandboxes are refused with a clear error |

## 9. Delivery

| PR | Contents |
|---|---|
| 1 | This spec, the create, list, get and delete API, SQLite, a fake orchestrator, tests and CI |
| 2 | Landing page, control panel and CLI |
| 3 | Server setup, orchestrator, Firecracker and network rules |
| 4 | Guest agent: commands and files |
| 5 | Expiry, cleanup after a restart and a security pass |

A person merges each PR. Each one gets a short comparison of what every reviewer caught, missed or
got wrong.

## 10. Testing

- Every API action has success and failure tests that use the fake orchestrator.
- CI checks, tests and builds every PR.
- From PR 4, one test on the real server creates a sandbox, runs Python, reads a file back, deletes
  the sandbox and checks that no VM, disk or network interface is left.

## 11. Not in v0.1

Billing, user accounts, more than one server, snapshots, GPUs, custom images, a live terminal and
incoming connections to sandboxes.

## 12. Open risks

| Risk | How we find out |
|---|---|
| Blood may not be able to call Firecracker over a Unix socket | A small test at the start of PR 3 |
| Blood may not support vsock without calling C functions | A small test at the start of PR 4 |
| Blood changes almost daily | We pin version 0.0.25 and upgrade on purpose |
| No server has been chosen | Needed before PR 3 |
