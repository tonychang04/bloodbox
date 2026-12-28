"""Lets AI agents use bloodbox through the Model Context Protocol, over stdin and stdout.

    {"mcpServers": {"bloodbox": {"command": "bloodbox-mcp", "env": {"BLOODBOX_API_KEY": "..."}}}}
"""

from __future__ import annotations

import json
import sys
from collections.abc import Callable
from dataclasses import asdict
from http.client import HTTPException
from typing import Any, TextIO
from urllib.parse import quote

from . import Bloodbox, BloodboxError, Sandbox

VERSIONS = ("2025-06-18", "2025-03-26", "2024-11-05")
INSTRUCTIONS = (
    "Sandboxes are isolated Linux machines. Create one, run commands in it, and delete it when you're done. "
    "Commands run as a normal user in /work. Start servers with start_program, not with run_command."
)
ID = {"sandbox_id": {"type": "string", "description": "The sandbox's ID"}}
PATH = {"path": {"type": "string", "description": "An absolute path, such as /work/main.py"}}


def _describe(sandbox: Sandbox) -> dict[str, Any]:
    keep = ("id", "name", "state", "reason", "image", "cpus", "memory_mb", "internet", "allow_hosts", "expires_at", "pause_on_timeout")
    return {key: sandbox.data[key] for key in keep if key in sandbox.data}


def _create(server: Bloodbox, args: dict[str, Any]) -> Any:
    return _describe(server.create(**args))


def _run(server: Bloodbox, args: dict[str, Any]) -> Any:
    return asdict(server.get(args.pop("sandbox_id")).run(**args))


def _write(server: Bloodbox, args: dict[str, Any]) -> Any:
    server.get(args["sandbox_id"]).write(args["path"], args["content"])
    return "written"


def _read(server: Bloodbox, args: dict[str, Any]) -> Any:
    return server.get(args["sandbox_id"]).read(args["path"]).decode(errors="replace")


def _output(server: Bloodbox, args: dict[str, Any]) -> Any:
    sandbox, program = server.get(args.pop("sandbox_id")), args.pop("program_id")
    return asdict(sandbox.output(program, **args))


def _delete(server: Bloodbox, args: dict[str, Any]) -> Any:
    # Looking it up first would fail if an earlier try already deleted it.
    server.request("DELETE", f"/sandboxes/{quote(args['sandbox_id'], safe='')}")
    return "deleted"


Tool = tuple[str, dict[str, Any], list[str], Callable[[Bloodbox, dict[str, Any]], Any]]

TOOLS: dict[str, Tool] = {
    "create_sandbox": ("Start a new sandbox and return its ID", {
        "name": {"type": "string", "description": "Lowercase letters, digits and hyphens"},
        "image": {"type": "string"},
        "cpus": {"type": "integer"},
        "memory_mb": {"type": "integer"},
        "timeout_minutes": {"type": "integer", "description": "Minutes until it's deleted. 30 by default"},
        "pause_on_timeout": {"type": "boolean", "description": "Pause it instead of deleting it when its time is up"},
        "internet": {"type": "boolean"},
        "allow_hosts": {"type": "array", "items": {"type": "string"}, "description": "Only allow these hosts, such as *.pypi.org"},
        "snapshot": {"type": "string", "description": "Start from this snapshot's ID"},
    }, [], _create),
    "list_sandboxes": ("List all sandboxes", {}, [], lambda server, _: [_describe(found) for found in server.list()]),
    "run_command": ("Run a shell command and wait until it ends", {
        **ID,
        "command": {"type": "string"},
        "cwd": {"type": "string"},
        "timeout_seconds": {"type": "integer", "description": "60 by default, and at most 600"},
    }, ["sandbox_id", "command"], _run),
    "write_file": ("Create or replace a text file", {**ID, **PATH, "content": {"type": "string"}}, ["sandbox_id", "path", "content"], _write),
    "read_file": ("Read a text file", {**ID, **PATH}, ["sandbox_id", "path"], _read),
    "list_files": ("List a folder", {**ID, **PATH}, ["sandbox_id", "path"],
                   lambda server, args: [asdict(entry) for entry in server.get(args["sandbox_id"]).list_files(args["path"])]),
    "start_program": ("Start a program that keeps running, such as a web server", {**ID, "command": {"type": "string"}, "cwd": {"type": "string"}},
                      ["sandbox_id", "command"], lambda server, args: asdict(server.get(args.pop("sandbox_id")).start(**args))),
    "read_program_output": ("Read what a program from start_program printed", {
        **ID,
        "program_id": {"type": "integer"},
        "offset": {"type": "integer", "description": "The next_offset of the last answer"},
        "wait_seconds": {"type": "integer", "description": "Wait this long for new output, at most 30"},
    }, ["sandbox_id", "program_id"], _output),
    "stop_program": ("Stop a program and everything it started", {**ID, "program_id": {"type": "integer"}}, ["sandbox_id", "program_id"],
                     lambda server, args: asdict(server.get(args["sandbox_id"]).stop(args["program_id"]))),
    "share_port": ("Get a link to a web server in the sandbox. Anyone with the link can open it", {**ID, "port": {"type": "integer"}},
                   ["sandbox_id", "port"], lambda server, args: server.get(args["sandbox_id"]).share(args["port"])),
    "fork_sandbox": ("Copy a running sandbox, with its files and running programs", {**ID, "count": {"type": "integer"}}, ["sandbox_id"],
                     lambda server, args: [_describe(copy) for copy in server.get(args["sandbox_id"]).fork(args.get("count", 1))]),
    "pause_sandbox": ("Save a sandbox with its memory, and free its CPUs and memory", ID, ["sandbox_id"],
                      lambda server, args: _describe(server.get(args["sandbox_id"]).pause())),
    "resume_sandbox": ("Continue a paused sandbox", ID, ["sandbox_id"],
                       lambda server, args: _describe(server.get(args["sandbox_id"]).resume())),
    "delete_sandbox": ("Delete a sandbox and its files. This can't be undone", ID, ["sandbox_id"], _delete),
}


TYPES: dict[str, type] = {"string": str, "integer": int, "boolean": bool, "array": list}


def _fits(value: Any, schema: dict[str, Any]) -> bool:
    # In Python, True is also an int.
    if not isinstance(value, TYPES[schema["type"]]) or (schema["type"] == "integer" and isinstance(value, bool)):
        return False
    return schema["type"] != "array" or all(_fits(item, schema["items"]) for item in value)


def _call(server: Bloodbox, name: str, args: dict[str, Any]) -> dict[str, Any]:
    _, properties, required, run = TOOLS[name]
    try:
        unknown, missing = sorted(args.keys() - properties.keys()), [key for key in required if key not in args]
        if unknown or missing:
            raise ValueError(f"missing: {missing}, unknown: {unknown}")
        for key, value in args.items():
            if not _fits(value, properties[key]):
                raise ValueError(f"{key} has to be of type {properties[key]['type']}")
        found = run(server, dict(args))
        text = found if isinstance(found, str) else json.dumps(found, ensure_ascii=False)
        return {"content": [{"type": "text", "text": text}], "isError": False}
    except (BloodboxError, HTTPException, OSError, ValueError, TypeError, AttributeError) as error:
        # The agent can read this and try something else.
        return {"content": [{"type": "text", "text": str(error)}], "isError": True}


def answer(server: Bloodbox, message: Any) -> dict[str, Any] | None:
    """Answers one message. Returns None for notifications."""
    if not isinstance(message, dict) or "method" not in message:
        # Answers to requests that this server never sends.
        if isinstance(message, dict) and ("result" in message or "error" in message):
            return None
        return {"jsonrpc": "2.0", "id": None, "error": {"code": -32600, "message": "not a request"}}
    if "id" not in message:
        return None
    method, params = message["method"], message.get("params", {})
    if not isinstance(params, dict):
        return {"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32602, "message": "params has to be an object"}}
    result: dict[str, Any]
    if method == "initialize":
        asked = params.get("protocolVersion")
        result = {
            "protocolVersion": asked if asked in VERSIONS else VERSIONS[0],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "bloodbox", "version": "0.1.0"},
            "instructions": INSTRUCTIONS,
        }
    elif method == "ping":
        result = {}
    elif method == "tools/list":
        result = {"tools": [
            {"name": name, "description": text, "inputSchema": {"type": "object", "properties": properties, "required": required}}
            for name, (text, properties, required, _) in TOOLS.items()
        ]}
    elif method == "tools/call" and isinstance(params.get("name"), str) and params["name"] in TOOLS:
        args = params.get("arguments") or {}
        if not isinstance(args, dict):
            return {"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32602, "message": "arguments has to be an object"}}
        result = _call(server, params["name"], args)
    else:
        code, text = (-32602, "unknown tool") if method == "tools/call" else (-32601, "unknown method")
        return {"jsonrpc": "2.0", "id": message["id"], "error": {"code": code, "message": text}}
    return {"jsonrpc": "2.0", "id": message["id"], "result": result}


def serve(server: Bloodbox, source: TextIO, sink: TextIO) -> None:
    for line in source:
        if not line.strip():
            continue
        try:
            message = json.loads(line)
            reply: Any
            if isinstance(message, list) and message:
                # Version 2025-03-26 allows several messages at once.
                reply = [one for one in (answer(server, each) for each in message) if one is not None] or None
            else:
                reply = answer(server, message)
        except ValueError:
            reply = {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "not JSON"}}
        if reply is not None:
            sink.write(json.dumps(reply) + "\n")
            sink.flush()


def main() -> None:
    try:
        server = Bloodbox()
    except ValueError as error:
        sys.exit(f"bloodbox-mcp: {error}")
    try:
        serve(server, sys.stdin, sys.stdout)
    except (BrokenPipeError, KeyboardInterrupt):
        pass


if __name__ == "__main__":
    main()
