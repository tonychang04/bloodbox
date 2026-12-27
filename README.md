# bloodbox

Self-hosted sandboxes for AI agents, written in [Blood](https://blood-lang.org).

> **Experimental. Not for production.** The API works, but it uses a fake orchestrator: no VMs are
> started yet. Blood itself is early pre-alpha.

The full plan is in [docs/SPEC.md](docs/SPEC.md).

## Run it

You need [Blood 0.0.25](https://github.com/anomalyco/blood#get-started) and Clang 16 or newer.

```sh
cd blood
export BLOODBOX_API_KEY="$(openssl rand -hex 32)"
blood pkg fetch
blood run
```

In another terminal with the same `BLOODBOX_API_KEY`:

```sh
curl -X POST -H "Authorization: Bearer $BLOODBOX_API_KEY" \
  -d '{"name":"demo"}' http://127.0.0.1:8080/v1/sandboxes
curl -H "Authorization: Bearer $BLOODBOX_API_KEY" http://127.0.0.1:8080/v1/sandboxes
```

Records are kept in `bloodbox.db`. Set `BLOODBOX_DB` to use another file.

## Test it

```sh
cd blood
blood pkg fetch && blood check && blood test
```

## License

MIT
