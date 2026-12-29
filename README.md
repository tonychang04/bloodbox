<p align="center"><a href="https://bloodbox.vercel.app"><img src="docs/banner.jpg" alt="bloodbox: run code you don't trust on a server you own" width="100%"></a></p>

<p align="center"><b>Fast. Open source. Bring your own compute.</b><br>
Sandboxes for AI agents. Each one is a real Linux microVM on your own server.</p>

<p align="center"><a href="#try-it">Try it</a> · <a href="docs/DEPLOY.md">Install it</a> · <a href="#how-fast-is-it">Numbers</a> · <a href="sdk">Python, TypeScript and MCP</a> · <a href="docs/EXTENDING.md">API</a></p>

```console
$ id=$(bloodbox create --name demo)
$ bloodbox exec "$id" python3 -c 'print(6 * 7)'
42
$ bloodbox rm "$id"
```

> **This is an experiment. Don't use it for anything that matters yet.** No person has done a
> [security review](SECURITY.md) so far.

## How fast is it?

| | Rust version | Blood version |
|---|---|---|
| **Run a command** in a running sandbox | **2 to 3 ms** | **2 ms** |
| **Resume** a paused sandbox, with its memory and programs | **0.08 to 0.18 s** | **0.08 to 0.19 s** |
| Create a sandbox | 1.0 to 1.2 s | 1.0 to 1.2 s |
| Create a sandbox, on XFS | 0.7 to 0.8 s | 0.7 to 0.8 s |
| Run a small Python script | 31 to 41 ms | 32 to 43 ms |
| Write a 1 MB file | 6 to 8 ms | 6 to 8 ms |
| Pause, with 512 MB of memory | 1.4 to 2.8 s | 1.4 to 2.9 s |
| Copy a running sandbox | 4.2 to 6.6 s | 4.2 to 7.6 s |
| **Copy a running sandbox, on XFS** | **1.5 to 2.2 s** | **1.5 to 2.2 s** |
| API requests per second | 2400 to 4100 | 2600 to 4400 |
| **Memory of an idle sandbox** that was promised 512 MB | **61 to 63 MB** | **68 to 69 MB** |
| Memory of the server itself | 15 to 20 MB | 85 to 100 MB |

Each number is the median of 30 rounds with real microVMs, and the range goes from the fastest to the slowest of the
cloud machines, which all had 4 CPUs and 16 GB. The time is what a client on the same server
waits, so add your network. Everything is on ext4, unless it says XFS. [XFS is faster](docs/DEPLOY.md#make-copying-faster)
because it can share the content of disks.

Measure your own server with [`scripts/bench.py`](scripts/bench.py).

## What's in the box

| | |
|---|---|
| **Real microVMs** | Every sandbox has its own Linux kernel, with [Firecracker](https://firecracker-microvm.github.io) |
| **Pause and resume** | Freeze a sandbox with its running programs, and continue it later. With `--pause-on-timeout`, that also happens when its time is up, so no work is lost |
| **Copy and save** | Start copies of a running sandbox, or new ones from a snapshot |
| **Live terminal** | In your browser, or with `bloodbox shell` |
| **Background programs** | Start a server, follow its output, and share it with a secret link |
| **A closed network** | Sandboxes reach the internet, but not your server, each other or your private network |
| **Limits and secrets** | Allow only some websites, and let code use an API without seeing its key |
| **Overselling** | Promise more CPU and memory than the server has, with limits that protect it |
| **Your own images** | An image is a Dockerfile |
| **Many ways to use it** | HTTP API, control panel, command line, [Python, TypeScript and MCP](sdk) |

Pausing, copying and the closed network need the Firecracker backend. There's also a Docker backend for machines without
KVM, but only for code you trust.

It doesn't have GPUs, user accounts or several servers.

## Try it

You need [rustup](https://rustup.rs), Git and a C compiler. On Ubuntu or Debian,
`sudo apt install build-essential git` installs the last two. This starts the whole server with a fake backend, which
doesn't start VMs and only repeats your commands back:

```sh
git clone https://github.com/tonychang04/bloodbox && cd bloodbox/rust
export BLOODBOX_API_KEY="$(openssl rand -hex 32)" && echo "$BLOODBOX_API_KEY"
cargo run -p bloodbox
```

Open <http://127.0.0.1:8080/app> and sign in with the key.

**For real microVMs, follow [Run bloodbox on your own server](docs/DEPLOY.md).** It needs Linux with
KVM.

## How it works

```
Browser, command line or agent
        | HTTP + API key
+-------v--------------- your server ----------------+
| bloodbox: API, website, limits, clean-up -- SQLite |
|     | starts and stops         | commands, files   |
| Firecracker microVM  ...  microVM                  |
|   `- agent                  `- agent               |
+----------------------------------------------------+
```

The server doesn't run as root. A small script sets up the network once, when the machine boots.

- [Run it on your own server](docs/DEPLOY.md), including how much to oversell
- [Use it from Python, TypeScript or an AI agent](sdk)
- [Extend it](docs/EXTENDING.md) with images, backends and new actions, and the full API
- [The design](docs/SPEC.md)
- [How the AI code reviewers did](docs/REVIEWERS.md)

## Two languages

bloodbox is also a test of [Blood](https://blood-lang.org), a new programming language. The whole
project exists twice: [`rust/`](rust) and [`blood/`](blood) each have a server, website, command line,
agent, and Docker and Firecracker backends. **They're interchangeable.** They use the same API, database and
files, and each one's command line works with the other's server. A paused Firecracker sandbox can even be
resumed by the other version. Only with Docker, the Rust server needs the Rust agent.

CI runs the same checks on both: more than 80 API checks, a comparison of every page of the website, the
same agent tests, and the same tests with real microVMs.

The Blood version also has `bloodbox top`, a terminal dashboard to watch and control all sandboxes. It works with
either server.

<img src="docs/top.png" alt="bloodbox top: server use, a list of sandboxes, and the output of a program" width="640">

**For a real server, use the Rust version.** Blood is still pre-alpha. The Blood version also has a few limits:

- Requests with secrets go through `openssl`, and the command line uses `curl`, because Blood's own TLS isn't
  audited yet. `bloodbox shell` only works over an SSH tunnel.
- The Docker backend needs Docker on Linux itself, not Docker Desktop. Delete Docker sandboxes before you switch
  versions, because each version only finds its own containers.
- It answers up to 240 connections at once, and preview links can use half of them. A sandbox with limited
  internet access can have 32 connections open, and all of them together 180.

To try it, you need curl, Git and Clang 16 or newer: `sudo apt install clang curl git` on Ubuntu 24.04 or Debian 13. If that isn't your default `clang`, set `BLOOD_CC` to its path. The first
line installs [Blood](https://github.com/anomalyco/blood) 0.0.25 in your home folder.

```sh
curl -fsSL https://blood-lang.org/install.sh | sh -s -- --version 0.0.25
export PATH="$HOME/.blood/bin:$PATH"

git clone https://github.com/tonychang04/bloodbox && cd bloodbox/blood
export BLOODBOX_API_KEY="$(openssl rand -hex 32)" && echo "$BLOODBOX_API_KEY"
blood pkg fetch
blood run
```

For real microVMs, [the deploy guide](docs/DEPLOY.md#install-the-blood-version) has the steps.

## Test it

| What | Command |
|---|---|
| Rust | `cd rust && cargo test --workspace` |
| Blood | `cd blood && blood pkg fetch && blood test` |
| Either one, over HTTP | `scripts/contract.sh path/to/bloodbox` |
| Both websites | `scripts/compare-web.sh path/to/rust/bloodbox path/to/blood/bloodbox` |
| Many clients, broken connections and crashes | `scripts/stress.py path/to/bloodbox` |
| Real sandboxes | `scripts/e2e.sh docker` or `scripts/e2e.sh firecracker`, on a running server |
| These guides | `scripts/test-docs.sh rust` or `scripts/test-docs.sh blood`, on a clean Ubuntu machine that you can throw away |
| Changing versions | `scripts/switch.sh path/to/the/other/bloodbox`, on an installed server |

CI runs all of them for every pull request, including real microVMs. [`scripts/bench.py`](scripts/bench.py) measures the
speed.

## License

MIT
