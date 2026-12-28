# Bloodbox v0.1 design

This is a proof of concept, not a production service. There are two versions, in Rust and in Blood, and both
follow this design. File names below are those of the Rust version.

## Goal

A small open source sandbox that you host yourself. An AI agent or a person gets a private Linux
microVM, runs code in it, and deletes it.

The project also tests two things: how Blood compares with Rust for the same system, and what seven AI
code reviewers catch, miss or get wrong on the same pull requests.

## Decisions

| Question | Decision |
|---|---|
| Host | One Linux server with KVM |
| Isolation | One Firecracker microVM per sandbox. Docker containers are for development only. |
| Users | One admin with one API key |
| Website | A public landing page and a private control panel, made on the server. Only the terminal page needs JavaScript. |
| Internet in sandboxes | On by default, with limits |
| Languages | Everything is written twice, in Rust and in Blood. Firecracker and Linux are used as they are. |

## Parts

| Part | Job |
|---|---|
| Server (`rust/server`) | API, website, key check, limits, records, and starting and stopping sandboxes |
| Backends (`firecracker.rs`, `docker.rs`) | Run the sandboxes. Five functions each, and five more for saving. |
| Agent (`rust/agent`) | Runs commands and handles files inside each sandbox |
| Network script (`deploy/network.sh`) | Sets up network devices and firewall rules as root, once per boot |

**One server process, without root.** An earlier plan had a separate process with root access for the
VMs. Setting up the network once at boot made that unnecessary, so nothing that faces the web has root.

**One agent for all backends.** The server sends the agent one request per connection: over vsock to a
microVM, or through `docker exec` to a container. After some requests, the connection then carries a
terminal, or the bytes of a program in the sandbox. The agent's answers aren't trusted, and their size is
limited.

## States

`starting -> running -> stopping -> deleted`

A sandbox that can't start, or that crashes, becomes `failed` and keeps its reason.

- The record is saved before the VM starts, so a crash can't leave a VM that nobody knows about.
- A sandbox that is starting can't be deleted. Otherwise its VM could be lost.
- Creates and deletes finish even if the client disconnects or the server is asked to stop.
- If a delete fails, the record stays `stopping` and deletion is tried again.

### Pausing, snapshots and forks

`running -> pausing -> paused -> starting -> running`

Only the Firecracker backend can do these. All three save the sandbox's memory, disk and CPU state.

| Action | What happens |
|---|---|
| Pause | The VM is saved and ends. Its CPUs, memory and network device are free for others. It doesn't expire. |
| Pause when its time is up | With `pause_on_timeout`, a sandbox is paused then instead of deleted. If that fails, for example because the disk is full, it goes on for 5 minutes and it's tried again. Such a sandbox is never deleted because of its time, not even if it failed. |
| Resume | The saved VM continues in a new process, possibly on another network device. |
| Snapshot | A copy is saved. The sandbox stops for a moment while its memory is written. |
| Fork | A temporary snapshot, and new sandboxes that start from it. Makes all copies or none. |

- **After an error, the server looks at what really exists**, not at what should have happened. If the VM
  still runs, a failed pause changes nothing. If the save is still complete, a failed resume can be tried
  again.
- **A save gets its final name last**, so a crash never leaves half a save that looks complete.
- **A restored VM has the old time and address.** A small root helper inside the VM corrects both. It
  only accepts connections from the server, not from programs in the sandbox.
- **Copies share memory** until they change it, because they map the same file.
- Open connections end, and a command that is running during a save loses its answer. Programs in the
  background go on.
- The kernel's random numbers are renewed in every copy. A program that keeps its own random state has
  the same state in all copies, so start such programs after forking.
- A save only works with the same Firecracker version and the same kind of CPU.

### Background programs, terminals and shared ports

- **Background programs** belong to the agent, so they go on when a client leaves. The agent keeps at least
  the newest 1 MB of output of each. A client asks for output from an offset, so it can miss nothing and ask
  again.
- **Terminals** are WebSockets. Each one is a new shell, which ends when the client leaves.
- **Shared ports** get an address with a secret random token, such as
  `https://3f9c….preview.example.com`. The server passes requests on through the agent, so this also works
  for sandboxes without internet, and nothing can connect to a sandbox directly.
- **Preview pages are not trusted.** They have their own addresses, so a browser keeps them apart from the
  control panel. The API and the panel never answer on a preview address.

**Only one server** can use a database or a data folder at a time.

**Clean-up** runs at startup and every 15 seconds. It compares the records with the VMs that are really
running or saved, marks missing ones as `failed`, stops unknown ones, and deletes expired sandboxes.
Restarting the server stops all microVMs, but paused sandboxes and snapshots stay.

## Limits

| Limit | Default | Maximum |
|---|---|---|
| Sandboxes at once | 5 | Set by the admin |
| CPUs per sandbox | 1 | 8 |
| Memory per sandbox | 512 MB | 16 GB |
| Disk per sandbox | 4 GB | Set when the image is built |
| Lifetime | 30 minutes | 24 hours |
| Paused sandboxes and snapshots | 10 | Set by the admin |
| Command time | 60 seconds | 10 minutes |
| Command output | 1 MB each for stdout and stderr | Same |
| Background programs per sandbox | 32 at once | Same |
| File size | 5 MB | 5 MB |

### Limited internet access

A sandbox with `allow_hosts` has **no network device**. Its only way out is a proxy, which the agent offers
on `127.0.0.1:3128` and connects to the server over vsock.

- The proxy only connects to the listed hosts, and never to this server, private networks or mail ports.
  It connects to the address that it checked, so a name can't change in between.
- Programs find the proxy through the usual variables, such as `HTTPS_PROXY`. A program that ignores them
  has no internet.
- **Secrets** are added by the proxy, outside the sandbox. A program sends a request to
  `http://127.0.0.1:3128/api.example.com/v1/x`, and the proxy sends it to `https://api.example.com/v1/x`
  with the secret header.
- For HTTPS to allowed hosts, the proxy sees the name but not the content. A big provider that hosts many
  websites behind one name could still be used to reach others.
- Code in the sandbox can use a secret as long as it runs, even though it can't read it. If the host repeats
  headers in its answers, the sandbox can see the secret.
- Values are stored in the database without encryption, and are never sent to clients.

### Overselling

The server promises more CPU and memory than it has, because most sandboxes are idle most of the time.
A new sandbox has to pass two checks:

1. **Promises:** the CPUs and memory of all sandboxes that haven't failed and aren't paused, plus the new one, stay within
   the server's total times a ratio (4 for CPU, 1.5 for memory). This check and the insert are one
   transaction, so parallel requests can't pass it together.
2. **Reality:** the server really has at least 512 MB of free memory.

If memory still runs out, Linux stops a sandbox before it stops the server.

## Network

- Each microVM has its own network device. Sandboxes can't reach each other or the server.
- Private address ranges and cloud metadata addresses are blocked.
- Email ports (25, 465 and 587) are blocked.
- Bandwidth and new connections are limited per sandbox.
- Nothing can connect in to a sandbox, except through a link that the admin makes for one port.

## Security

- The API key has at least 32 characters, is compared in constant time and is never logged. The server
  doesn't start without one.
- The server listens on `127.0.0.1` only. Caddy or nginx handles TLS in front of it.
- Commands run as a normal user inside the microVM.
- Signing in to the control panel sets a random session cookie that scripts can't read. Forms from other
  websites are refused, and so are terminal connections from them.

**Known gaps**

- Firecracker's jailer isn't used, because it needs root. The systemd service and Firecracker's own system
  call filter limit each VM process instead, but all of them run as the same user.
- Docker sandboxes share the server's kernel and can reach its network, and their disk use isn't limited.
- A program that detaches itself completely from its command can outlive the time limit. It still ends
  with its sandbox.
- Preview pages of different sandboxes can set cookies for each other, unless the preview domain is on the
  [public suffix list](https://publicsuffix.org).
- There's one key for everything, and no limit on sign-in attempts. The key is too long to guess.

## Not in v0.1

Billing, user accounts, more than one server, GPUs.
