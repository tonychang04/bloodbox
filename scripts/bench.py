#!/usr/bin/env python3
"""Measures a running bloodbox server with real sandboxes, and prints a table in Markdown.

    sudo --preserve-env=BLOODBOX_API_KEY scripts/bench.py [ROUNDS]

The server must have no sandboxes and room for three. Deletes the sandboxes it creates. Every request opens a new
connection, so the times include that. Memory is only measured as root and on the server itself, and nothing else there
may use Firecracker.
"""

import concurrent.futures
import json
import os
import statistics
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

URL = os.environ.get("BLOODBOX_URL", "http://127.0.0.1:8080")
KEY = os.environ["BLOODBOX_API_KEY"]
ROUNDS = int(sys.argv[1]) if len(sys.argv) > 1 else 20
times: dict[str, list[float]] = {}
LOCAL = urllib.parse.urlsplit(URL).hostname in ("127.0.0.1", "localhost", "::1")


def call(method, path, body=None):
    data = body if isinstance(body, bytes) else None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(f"{URL}/v1{path}", data=data, method=method)
    request.add_header("Authorization", f"Bearer {KEY}")
    try:
        with urllib.request.urlopen(request, timeout=120) as response:
            content = response.read()
    except urllib.error.HTTPError as error:
        done = len(times.get("Create a sandbox", []))
        sys.exit(f"{method} {path} failed in round {done}: {error.code} {error.read().decode()}")
    return json.loads(content) if response.headers.get("Content-Type", "").startswith("application/json") else content


def timed(name, *request):
    start = time.perf_counter()
    answer = call(*request)
    times.setdefault(name, []).append((time.perf_counter() - start) * 1000)
    return answer


def memory_mb(name):
    """What each process of this name uses, with shared memory counted once."""
    found = []
    for pid in subprocess.run(["pgrep", "-x", name], capture_output=True, text=True).stdout.split():
        with open(f"/proc/{pid}/smaps_rollup") as file:
            found.append(sum(int(line.split()[1]) for line in file if line.startswith("Pss:")) / 1024)
    return found


assert call("GET", "/sandboxes") == [], "the server already has sandboxes"

def measure():
    megabyte = os.urandom(1_000_000)
    for _ in range(ROUNDS):
        box = timed("Create a sandbox", "POST", "/sandboxes", {})["id"]
        here = f"/sandboxes/{box}"
        assert timed("Run a command", "POST", f"{here}/exec", {"command": "echo hi"})["stdout"] == "hi\n"
        assert timed("Run a Python script", "POST", f"{here}/exec", {"command": "python3 -c 'print(6*7)'"})["stdout"] == "42\n"
        timed("Write a 1 MB file", "PUT", f"{here}/files?path=/work/data", megabyte)
        assert timed("Read a 1 MB file", "GET", f"{here}/files?path=/work/data") == megabyte
        copy = timed("Copy a running sandbox", "POST", f"{here}/fork", {"count": 1})[0]["id"]
        assert call("POST", f"/sandboxes/{copy}/exec", {"command": "wc -c < /work/data"})["stdout"].strip() == "1000000"
        timed("Delete a sandbox", "DELETE", f"/sandboxes/{copy}")
        timed("Pause", "POST", f"{here}/pause")
        timed("Resume", "POST", f"{here}/resume", {})
        assert call("POST", f"{here}/exec", {"command": "echo hi"})["stdout"] == "hi\n"
        call("DELETE", here)

    print("| What | Median | 95% are faster than |\n|---|---|---|")
    for name, all_times in times.items():
        slow = statistics.quantiles(all_times, n=20)[18] if len(all_times) > 1 else all_times[0]
        print(f"| {name} | {statistics.median(all_times):.0f} ms | {slow:.0f} ms |")

    count = 4000
    with concurrent.futures.ThreadPoolExecutor(16) as pool:
        start = time.perf_counter()
        list(pool.map(lambda _: call("GET", "/server"), range(count)))
        print(f"\nAPI requests per second, 16 at once: {count / (time.perf_counter() - start):.0f}")
    if os.geteuid() == 0 and LOCAL:
        for _ in range(3):
            call("POST", "/sandboxes", {})
        time.sleep(5)
        print(f"Memory of the server: {sum(memory_mb('bloodbox')):.0f} MB")
        print(f"Memory of an idle sandbox: {statistics.mean(memory_mb('firecracker')):.0f} MB")


try:
    measure()
finally:
    for left in call("GET", "/sandboxes"):
        call("DELETE", f"/sandboxes/{left['id']}")
