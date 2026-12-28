"""Python client for bloodbox, self-hosted sandboxes for AI agents.

    from bloodbox import Bloodbox

    with Bloodbox().create(name="demo") as sandbox:
        print(sandbox.run("python3 -c 'print(6 * 7)'").stdout)

It only needs Python's standard library. Settings come from BLOODBOX_URL and BLOODBOX_API_KEY.
"""

from __future__ import annotations

import json
import os
import urllib.error
import urllib.request
from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass, fields
from typing import Any
from urllib.parse import quote, urlsplit

__all__ = [
    "Bloodbox", "BloodboxError", "FileEntry", "Output", "Program", "Result", "Sandbox", "Secret", "Snapshot",
]


class BloodboxError(Exception):
    """The server refused a request. `code` stays the same between versions, and the message can change."""

    def __init__(self, status: int, code: str, message: str) -> None:
        super().__init__(message)
        self.status = status
        self.code = code


@dataclass(frozen=True)
class Result:
    """What a command did. `exit_code` is None if it was killed."""

    stdout: str
    stderr: str
    exit_code: int | None
    timed_out: bool
    truncated: bool


@dataclass(frozen=True)
class FileEntry:
    name: str
    is_dir: bool
    bytes: int


@dataclass(frozen=True)
class Program:
    """A program that runs in the background."""

    id: int
    command: str
    running: bool
    exit_code: int | None


@dataclass(frozen=True)
class Output(Program):
    """Part of a program's output. Ask for `next_offset` next."""

    output: str
    offset: int
    next_offset: int


@dataclass(frozen=True)
class Snapshot:
    id: str
    name: str
    created_at: str
    image: str
    cpus: int
    memory_mb: int
    internet: bool
    allow_hosts: list[str]


@dataclass(frozen=True)
class Secret:
    """A header that is added to requests for a host, outside the sandbox."""

    host: str
    header: str
    value: str

    def __repr__(self) -> str:
        return f"Secret(host={self.host!r}, header={self.header!r})"


def _build(kind: Any, data: Mapping[str, Any]) -> Any:
    """Ignores fields that a newer server may send."""
    return kind(**{field.name: data[field.name] for field in fields(kind)})


class _NoRedirects(urllib.request.HTTPRedirectHandler):
    """A redirect could send the key, files or commands somewhere else."""

    def redirect_request(self, *_: Any) -> None:
        return None


class Bloodbox:
    """A connection to a bloodbox server."""

    def __init__(self, url: str | None = None, api_key: str | None = None, *, timeout: float = 660) -> None:
        self._url = (url or os.environ.get("BLOODBOX_URL") or "http://127.0.0.1:8080").rstrip("/")
        key = api_key or os.environ.get("BLOODBOX_API_KEY")
        if not key:
            raise ValueError("pass api_key or set BLOODBOX_API_KEY")
        parts = urlsplit(self._url)
        local = parts.scheme == "http" and parts.hostname in ("127.0.0.1", "localhost", "::1")
        if parts.scheme != "https" and not local:
            raise ValueError("the URL must start with https://, or the key could be read on the way")
        self._key = key
        self._timeout = timeout
        # A proxy from the environment would get the key of a local server.
        handlers: list[Any] = [_NoRedirects()]
        if local:
            handlers.append(urllib.request.ProxyHandler({}))
        self._opener = urllib.request.build_opener(*handlers)

    def request(self, method: str, path: str, body: bytes | None = None) -> bytes:
        """Sends one request to the API. `path` starts after `/v1`."""
        request = urllib.request.Request(f"{self._url}/v1{path}", data=body, method=method)
        request.add_header("Authorization", f"Bearer {self._key}")
        if body is not None:
            request.add_header("Content-Type", "application/octet-stream")
        try:
            with self._opener.open(request, timeout=self._timeout) as response:
                return response.read()
        except urllib.error.HTTPError as error:
            with error:
                content = error.read()
            try:
                problem = json.loads(content)
                code, message = problem["code"], problem["message"]
            except (ValueError, KeyError, TypeError):
                code, message = "unknown", f"the server answered {error.code}"
            raise BloodboxError(error.code, code, message) from None

    def _json(self, method: str, path: str, body: Mapping[str, Any] | None = None) -> Any:
        sent = None if body is None else json.dumps({k: v for k, v in body.items() if v is not None}).encode()
        return json.loads(self.request(method, path, sent))

    def info(self) -> dict[str, Any]:
        """The server's images, limits and use."""
        return self._json("GET", "/server")

    def create(
        self,
        *,
        name: str | None = None,
        image: str | None = None,
        cpus: int | None = None,
        memory_mb: int | None = None,
        timeout_minutes: int | None = None,
        internet: bool | None = None,
        snapshot: Snapshot | str | None = None,
        allow_hosts: Sequence[str] | None = None,
        secrets: Sequence[Secret] = (),
        pause_on_timeout: bool | None = None,
    ) -> Sandbox:
        """Starts a sandbox. Everything that is left out gets the server's default.

        With `pause_on_timeout`, it's paused instead of deleted when its time is up.
        """
        made = self._json("POST", "/sandboxes", {
            "name": name,
            "image": image,
            "cpus": cpus,
            "memory_mb": memory_mb,
            "timeout_minutes": timeout_minutes,
            "internet": internet,
            "snapshot": snapshot.id if isinstance(snapshot, Snapshot) else snapshot,
            "allow_hosts": None if allow_hosts is None else list(allow_hosts),
            "secrets": [{"host": s.host, "header": s.header, "value": s.value} for s in secrets] or None,
            "pause_on_timeout": pause_on_timeout,
        })
        return Sandbox(self, made)

    def get(self, sandbox_id: str) -> Sandbox:
        return Sandbox(self, self._json("GET", f"/sandboxes/{quote(sandbox_id, safe='')}"))

    def list(self) -> list[Sandbox]:
        """All sandboxes, oldest first."""
        return [Sandbox(self, found) for found in self._json("GET", "/sandboxes")]

    def snapshots(self) -> list[Snapshot]:
        """All snapshots, oldest first."""
        return [_build(Snapshot, found) for found in self._json("GET", "/snapshots")]

    def delete_snapshot(self, snapshot: Snapshot | str) -> None:
        """Sandboxes that were made from it aren't affected."""
        snapshot_id = snapshot.id if isinstance(snapshot, Snapshot) else snapshot
        self.request("DELETE", f"/snapshots/{quote(snapshot_id, safe='')}")


class Sandbox:
    """A sandbox. Used with `with`, it's deleted at the end."""

    def __init__(self, server: Bloodbox, data: Mapping[str, Any]) -> None:
        self._server = server
        self._update(data)

    def _update(self, data: Mapping[str, Any]) -> Sandbox:
        self.id: str = data["id"]
        self.name: str = data["name"]
        self.state: str = data["state"]
        self.reason: str = data["reason"]
        self.expires_at: str = data["expires_at"]
        self.data = dict(data)
        self._path = f"/sandboxes/{quote(self.id, safe='')}"
        return self

    def __repr__(self) -> str:
        return f"Sandbox(id={self.id!r}, name={self.name!r}, state={self.state!r})"

    def __enter__(self) -> Sandbox:
        return self

    def __exit__(self, *_: object) -> None:
        self.delete()

    def _json(self, method: str, action: str, body: Mapping[str, Any] | None = None) -> Any:
        return self._server._json(method, self._path + action, body)

    def refresh(self) -> Sandbox:
        """Reads its state again."""
        return self._update(self._json("GET", ""))

    def run(
        self,
        command: str,
        *,
        env: Mapping[str, str] | None = None,
        cwd: str | None = None,
        timeout_seconds: int | None = None,
    ) -> Result:
        """Runs a shell command and waits until it ends. A failing command isn't an error here."""
        body = {"command": command, "env": dict(env or {}), "cwd": cwd, "timeout_seconds": timeout_seconds}
        return _build(Result, self._json("POST", "/exec", body))

    def read(self, path: str) -> bytes:
        return self._server.request("GET", f"{self._path}/files?path={quote(path, safe='')}")

    def read_text(self, path: str) -> str:
        return self.read(path).decode()

    def write(self, path: str, content: bytes | str) -> None:
        """Creates missing folders, and replaces an existing file."""
        body = content.encode() if isinstance(content, str) else content
        self._server.request("PUT", f"{self._path}/files?path={quote(path, safe='')}", body)

    def list_files(self, path: str) -> list[FileEntry]:
        found = self._json("GET", f"/files/list?path={quote(path, safe='')}")
        return [_build(FileEntry, entry) for entry in found]

    def start(self, command: str, *, env: Mapping[str, str] | None = None, cwd: str | None = None) -> Program:
        """Starts a program that keeps running in the background."""
        return _build(Program, self._json("POST", "/processes", {"command": command, "env": dict(env or {}), "cwd": cwd}))

    def programs(self) -> list[Program]:
        return [_build(Program, found) for found in self._json("GET", "/processes")]

    def output(self, program: Program | int, *, offset: int = 0, wait_seconds: int = 0) -> Output:
        """Reads a program's output from `offset` on. If there is none yet, waits for it."""
        number = program.id if isinstance(program, Program) else program
        return _build(Output, self._json("GET", f"/processes/{number}?offset={offset}&wait_seconds={wait_seconds}"))

    def follow(self, program: Program | int) -> Iterator[str]:
        """Yields a program's output until it ends."""
        offset = 0
        while True:
            part = self.output(program, offset=offset, wait_seconds=20)
            if part.output:
                yield part.output
            elif not part.running:
                return
            offset = part.next_offset

    def stop(self, program: Program | int) -> Program:
        """Kills a program and everything it started."""
        number = program.id if isinstance(program, Program) else program
        return _build(Program, self._json("DELETE", f"/processes/{number}"))

    def share(self, port: int) -> str:
        """Returns a secret link to a web server in the sandbox. Anyone with the link can open it."""
        return self._json("POST", "/ports", {"port": port})["url"]

    def unshare(self, port: int) -> None:
        self._server.request("DELETE", f"{self._path}/ports/{port}")

    def extend(self, minutes: int) -> Sandbox:
        """Keeps it for at least this long from now."""
        return self._update(self._json("POST", "/extend", {"timeout_minutes": minutes}))

    def pause(self) -> Sandbox:
        """Saves it with its memory, and frees its CPUs and memory."""
        return self._update(self._json("POST", "/pause"))

    def resume(self, minutes: int | None = None) -> Sandbox:
        """Continues it where it stopped."""
        return self._update(self._json("POST", "/resume", {"timeout_minutes": minutes}))

    def fork(self, count: int = 1, *, name: str | None = None, minutes: int | None = None) -> list[Sandbox]:
        """Copies it, with its files and running programs. Makes all copies or none."""
        made = self._json("POST", "/fork", {"count": count, "name": name, "timeout_minutes": minutes})
        return [Sandbox(self._server, copy) for copy in made]

    def snapshot(self, name: str | None = None) -> Snapshot:
        """Saves a copy. New sandboxes can start from it."""
        return _build(Snapshot, self._json("POST", "/snapshot", {"name": name}))

    def delete(self) -> None:
        """Deletes it with its files. Works even if it's already gone."""
        self._server.request("DELETE", self._path)
