# bloodbox

Self-hosted sandboxes for AI agents, built twice: once in [Blood](https://blood-lang.org) and once
in Rust. Both have the same API and pass the same checks.

> **Experimental. Not for production.** The API works, but it uses a fake orchestrator: no VMs are
> started yet. Blood itself is early pre-alpha.

The full plan is in [docs/SPEC.md](docs/SPEC.md).

## Run it

Set a key first. Both versions listen on `127.0.0.1:8080`, so run one at a time.

```sh
export BLOODBOX_API_KEY="$(openssl rand -hex 32)"
```

**Rust** (needs [rustup](https://rustup.rs)):

```sh
cd rust && cargo run
```

**Blood** (needs [Blood 0.0.25](https://github.com/anomalyco/blood#get-started) and Clang 16 or newer):

```sh
cd blood && blood pkg fetch && blood run
```

Then, in another terminal with the same `BLOODBOX_API_KEY`:

```sh
curl -X POST -H "Authorization: Bearer $BLOODBOX_API_KEY" \
  -d '{"name":"demo"}' http://127.0.0.1:8080/v1/sandboxes
curl -H "Authorization: Bearer $BLOODBOX_API_KEY" http://127.0.0.1:8080/v1/sandboxes
```

Records are kept in `bloodbox.db` in the folder you start from. Set `BLOODBOX_DB` to use another file.

## Test it

| What | Command |
|---|---|
| Rust | `cd rust && cargo test` |
| Blood | `cd blood && blood pkg fetch && blood test` |
| Either server, over real HTTP | `scripts/contract.sh path/to/bloodbox` |

## License

MIT
