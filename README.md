# bloodbox

Self-hosted sandboxes for AI agents. On a Linux server with KVM, each one is a Firecracker microVM
with its own kernel.

```console
$ id=$(bloodbox create --name demo)
$ bloodbox exec "$id" python3 -c 'print(6 * 7)'
42
$ bloodbox rm "$id"
```

> **This is an experiment. Don't use it for anything that matters yet.**

## What it does

- **Sandboxes:** create one in about a second, choose its size and image, and give it a time limit.
- **Commands and files:** run anything, with a time limit, and read or write files.
- **A live terminal:** open a shell in your browser or with `bloodbox shell`.
- **Background programs and links:** start a web server, follow its output, and share it with a secret link.
- **Pause, save and fork:** freeze a sandbox with its running programs, continue it later, or start
  copies of it. Needs the Firecracker backend.
- **A closed network:** microVMs reach the internet, but not your server, each other or your private
  network. The Docker backend, for machines without KVM, doesn't have this protection.
- **Limits and secrets:** allow only some websites, and let code use an API without seeing its key.
- **Overselling:** promise more CPU and memory than the server has, with limits that protect it.
- **Many ways to use it:** an HTTP API, a control panel in the browser, a command-line tool,
  [Python and TypeScript SDKs, and an MCP server](sdk) for AI agents.
- **Your own images and backends:** images are Dockerfiles, and a VM backend is five functions.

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

## Two languages

bloodbox is also a test of [Blood](https://blood-lang.org), a new programming language. The whole
project exists twice: [`rust/`](rust) and [`blood/`](blood) each have a server, website, command line,
agent, and Docker and Firecracker backends. **They're interchangeable.** They use the same API, database and
files, and each one's command line works with the other's server. A paused Firecracker sandbox can even be
resumed by the other version. Only with Docker, the Rust server needs the Rust agent.

CI runs the same checks on both: more than 80 API checks, a comparison of every page of the website, the
same agent tests, and the same tests with real microVMs.

**For a real server, use the Rust version.** Blood is still pre-alpha. The Blood version also has a few limits:

- Requests with secrets go through `openssl`, and the command line uses `curl`, because Blood's own TLS isn't
  audited yet. `bloodbox shell` only works over an SSH tunnel.
- The Docker backend needs Docker on Linux itself, not Docker Desktop. Delete Docker sandboxes before you switch
  versions, because each version only finds its own containers.
- It answers up to 240 connections at once, and preview links can use half of them. A sandbox with limited
  internet access can have 32 connections open, and all of them together 180.

To try it, you need Git and Clang 16 or newer: `sudo apt install clang git` on Ubuntu 24.04 or Debian 13. If that isn't your default `clang`, set `BLOOD_CC` to its path. The first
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
| Real sandboxes | `scripts/e2e.sh docker` or `scripts/e2e.sh firecracker`, on a running server |
| These guides | `scripts/test-docs.sh rust` or `scripts/test-docs.sh blood`, on a clean Ubuntu machine that you can throw away |
| Changing versions | `scripts/switch.sh path/to/the/other/bloodbox`, on an installed server |

CI runs all of them for every pull request, including real microVMs.

## License

MIT
