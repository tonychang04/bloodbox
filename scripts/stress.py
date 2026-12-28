#!/usr/bin/env python3
"""Puts a server under stress: many clients at once, broken and slow connections, and crashes.

    scripts/stress.py path/to/bloodbox [SECONDS]              starts its own server with the fake backend
    sudo --preserve-env=BLOODBOX_API_KEY scripts/stress.py --installed [SECONDS]
                                                              uses the installed server and real microVMs

Fails if the server answers with an unexpected error, forgets or keeps something it shouldn't, breaks its limits,
stops answering, or keeps growing. Deletes every sandbox on the server.
"""

import json
import os
import random
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from collections import Counter

INSTALLED = sys.argv[1] == "--installed"
SECONDS = int(sys.argv[2]) if len(sys.argv) > 2 else 30
KEY = os.environ["BLOODBOX_API_KEY"] if INSTALLED else "0123456789abcdef0123456789abcdef01234567"
PORT = int(os.environ.get("PORT", "8080"))
URL = f"http://127.0.0.1:{PORT}"
problems: list[str] = []
seen: Counter[str] = Counter()
slowest: dict[str, float] = {}


def call(method, path, body=None, timeout=120.0):
    data = body if isinstance(body, bytes) else None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(f"{URL}/v1{path}", data=data, method=method)
    request.add_header("Authorization", f"Bearer {KEY}")
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        with error:
            return error.code, error.read()


def ask(name, method, path, body=None):
    """Returns the answer, or None if the request was refused for a good reason."""
    start = time.monotonic()
    status, content = call(method, path, body)
    slowest[name] = max(slowest.get(name, 0), time.monotonic() - start)
    if status < 300:
        seen[name] += 1
        return content if name == "read" or not content else json.loads(content)
    code = json.loads(content)["code"]
    seen[f"{name}: {code}"] += 1
    # Another client may have just changed or deleted it, or taken the last free place. Anything else is wrong.
    makes_sense = status in (404, 409) and (code != "already_running" or name == "resume")
    if not makes_sense:
        problems.append(f"{name} {path}: {status} {content.decode()[:200]}")
    return None


class Server:
    def __init__(self):
        self.folder = tempfile.mkdtemp()
        self.process = None

    def start(self):
        if INSTALLED:
            subprocess.run(["systemctl", "start", "bloodbox"], check=True)
        else:
            # Another server here could have sandboxes that matter, and this deletes all.
            with socket.socket() as probe:
                if probe.connect_ex(("127.0.0.1", PORT)) == 0:
                    sys.exit(f"port {PORT} is already in use")
            settings = {"BLOODBOX_API_KEY": KEY, "BLOODBOX_PORT": str(PORT), "BLOODBOX_DB": f"{self.folder}/test.db",
                        "BLOODBOX_BACKEND": "fake", "BLOODBOX_MIN_FREE_MEMORY_MB": "0"}
            self.process = subprocess.Popen([sys.argv[1]], env={**os.environ, **settings}, stderr=open(f"{self.folder}/log", "ab"))
        for _ in range(300):
            try:
                if call("GET", "/server", timeout=2)[0] == 200:
                    return
            except OSError:
                time.sleep(0.1)
        sys.exit("the server did not start")

    def pid(self):
        if INSTALLED:
            shown = subprocess.run(["systemctl", "show", "-p", "MainPID", "--value", "bloodbox"], capture_output=True, text=True)
            return int(shown.stdout)
        return self.process.pid

    def crash(self):
        # systemd says 0 while there is no process, and a signal to 0 would go to this script.
        if pid := self.pid():
            os.kill(pid, 9)
        if self.process:
            self.process.wait()

    def use(self):
        """Its memory in MB and its open files."""
        pid = self.pid()
        memory = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True).stdout
        try:
            files = len(os.listdir(f"/proc/{pid}/fd"))
        except OSError:
            files = 0
        return int(memory) // 1024, files


def sandboxes():
    return json.loads(call("GET", "/sandboxes")[1])


def random_client(number, until):
    """Does random things with random sandboxes, and checks what comes back."""
    dice = random.Random(number)
    while time.monotonic() < until and len(problems) < 20:
        try:
            everyone = sandboxes()
            action = dice.choice(["create", "exec", "exec", "exec", "files", "files", "fork", "pause", "resume", "program", "extend", "delete", "server"])
            if action == "create" or not everyone:
                ask("create", "POST", "/sandboxes", {"name": f"stress-{number}", "memory_mb": 128})
                continue
            here = f"/sandboxes/{dice.choice(everyone)['id']}"
            if action == "exec":
                word = f"w{dice.getrandbits(64):x}"
                answer = ask("exec", "POST", f"{here}/exec", {"command": f"echo {word}"})
                if answer and word not in answer["stdout"]:
                    problems.append(f"exec returned something else: {answer}")
            elif action == "files":
                # Its own file, so another client can't change it in between.
                path = f"{here}/files?path=/work/file-{number}-{dice.getrandbits(64):x}"
                content = dice.randbytes(dice.choice([0, 1, 5000, 300_000]))
                if ask("write", "PUT", path, content) is not None:
                    back = ask("read", "GET", path)
                    if back is not None and back != content:
                        problems.append(f"a file came back changed: {len(content)} and {len(back)} bytes")
            elif action == "fork":
                ask("fork", "POST", f"{here}/fork", {"count": dice.choice([1, 2])})
            elif action == "resume":
                ask("resume", "POST", f"{here}/resume", {})
            elif action == "program":
                started = ask("start program", "POST", f"{here}/processes", {"command": "echo started"})
                if started:
                    ask("read program", "GET", f"{here}/processes/{started['id']}?wait_seconds=1")
            elif action == "extend":
                ask("extend", "POST", f"{here}/extend", {"timeout_minutes": 10})
            elif action == "delete":
                ask("delete", "DELETE", here)
            elif action == "server":
                check_limits()
            else:
                ask("pause", "POST", f"{here}/pause")
        # Also an answer that makes no sense.
        except Exception as error:  # noqa: BLE001
            problems.append(f"no answer: {type(error).__name__} {error}")


def check_limits():
    """Only counts what really runs. A paused sandbox is also counted by the server while it's being deleted."""
    limits = json.loads(call("GET", "/server")[1])["limits"]
    active = [found for found in sandboxes() if found["state"] in ("starting", "running", "pausing")]
    if len(active) > limits["max_sandboxes"] or sum(found["memory_mb"] for found in active) > limits["memory_mb"]:
        problems.append(f"more than allowed: {[(found['id'], found['state']) for found in active]} {limits}")


def rude_client(number, until):
    """Connections that end early, never end, or make no sense. None of them may hurt the others."""
    dice = random.Random(1000 + number)
    start = [
        b"GET / HTTP/1.1\r\nHost: a", b"\x16\x03\x01\x02\x00\x01", b"POST /v1/sandboxes HTTP/1.1\r\nHost: a\r\nContent-Length: 999999\r\n\r\n{",
        b"GET /v1/server HTTP/1.1\r\n" + b"X: y\r\n" * 5000, b"\r\n\r\n\r\n", b"GET /" + b"a" * 40000, b"",
        b"GET /v1/sandboxes HTTP/1.1\r\nHost: a\r\nAuthorization: Bearer " + KEY.encode() + b"\r\n\r\n",
    ]
    held = []
    while time.monotonic() < until:
        try:
            connection = socket.create_connection(("127.0.0.1", PORT), timeout=5)
            connection.sendall(dice.choice(start))
            held.append(connection)
        except OSError:
            pass
        if len(held) > 8:
            held.pop(dice.randrange(len(held))).close()
        time.sleep(0.02)
    for connection in held:
        connection.close()


def everything_works(when):
    """The state after a storm: everything the server lists can be used, and nothing else exists."""
    check_limits()
    deadline = time.monotonic() + 60
    while any(found["state"] not in ("running", "paused", "failed") for found in sandboxes()):
        if time.monotonic() > deadline:
            problems.append(f"{when}: stuck: {[(found['id'], found['state']) for found in sandboxes()]}")
            break
        time.sleep(0.5)
    for found in sandboxes():
        here = f"/sandboxes/{found['id']}"
        if found["state"] == "paused":
            continue
        if found["state"] == "running":
            answer = ask("exec", "POST", f"{here}/exec", {"command": "echo fine"})
            if not answer or "fine" not in answer["stdout"]:
                problems.append(f"{when}: a running sandbox doesn't work: {found['id']} {answer}")


def delete_all(when):
    # Clean-up can be busy with one for a moment, which is refused.
    deadline = time.monotonic() + 30
    while (left := sandboxes()) and time.monotonic() < deadline:
        for found in left:
            ask("delete", "DELETE", f"/sandboxes/{found['id']}")
    if left := sandboxes():
        problems.append(f"{when}: couldn't be deleted: {left}")
    info = json.loads(call("GET", "/server")[1])
    if any(info["used"].values()):
        problems.append(f"{when}: something is still counted: {info['used']}")
    if INSTALLED:
        time.sleep(1)
        running = subprocess.run(["pgrep", "-xc", "firecracker"], capture_output=True, text=True).stdout.strip()
        folders = os.listdir("/var/lib/bloodbox/vms") + os.listdir("/var/lib/bloodbox/saved")
        if running != "0" or folders:
            problems.append(f"{when}: left behind: {running} microVMs and {folders}")


def copy_while_used():
    """A microVM can't answer while it's being copied, so requests have to wait. Few of them may be interrupted."""
    made = ask("create", "POST", "/sandboxes", {"name": "copied", "memory_mb": 128})
    if not made:
        problems.append("couldn't create a sandbox to copy")
        return
    here = f"/sandboxes/{made['id']}"
    copying = threading.Event()
    copying.set()

    def use():
        while copying.is_set():
            try:
                answer = ask("exec while copied", "POST", f"{here}/exec", {"command": "echo fine"})
            except Exception as error:  # noqa: BLE001
                problems.append(f"no answer: {type(error).__name__} {error}")
                return
            if answer and "fine" not in answer["stdout"]:
                problems.append(f"exec returned something else: {answer}")

    clients = [threading.Thread(target=use) for _ in range(8)]
    for client in clients:
        client.start()
    copies = 0
    # Clean-up can be busy with it for a moment, which is refused.
    deadline = time.monotonic() + 90
    while copies < 3 and time.monotonic() < deadline:
        if saved := ask("snapshot", "POST", f"{here}/snapshot", {}):
            copies += 1
            ask("delete snapshot", "DELETE", f"/snapshots/{saved['id']}")
        else:
            time.sleep(0.2)
    if copies < 3:
        problems.append(f"a sandbox that is used could only be copied {copies} times")
    copying.clear()
    for client in clients:
        client.join()
    # Each client can lose one answer per copy. All others have to work.
    worked, lost = seen["exec while copied"], seen["exec while copied: interrupted"]
    if worked <= lost:
        problems.append(f"only {worked} commands worked while a sandbox was copied, and {lost} were interrupted")
    if slowest["exec while copied"] > 40:
        problems.append(f"a command waited {slowest['exec while copied']:.0f} s for a copy")


def storm(seconds, clients, rude):
    until = time.monotonic() + seconds
    threads = [threading.Thread(target=random_client, args=(n, until)) for n in range(clients)]
    threads += [threading.Thread(target=rude_client, args=(n, until)) for n in range(rude)]
    for thread in threads:
        thread.start()
    return threads


server = Server()
server.start()
delete_all("at the start")

for thread in storm(SECONDS / 3, 24, 8):
    thread.join()
everything_works("after the first storm")
delete_all("after the first storm")
first = server.use()
for thread in storm(SECONDS / 3, 24, 8):
    thread.join()
everything_works("after the second storm")
delete_all("after the second storm")
second = server.use()
print(f"memory and open files: {first[0]} MB and {first[1]}, then {second[0]} MB and {second[1]}")
if second[0] > first[0] * 1.5 + 20 or second[1] > first[1] + 20:
    problems.append(f"the server keeps growing: {first}, then {second}")

copy_while_used()
everything_works("after copying")
delete_all("after copying")

for round_number in range(4):
    threads = storm(SECONDS / 12, 12, 2)
    time.sleep(SECONDS / 24)
    before = len(problems)
    server.crash()
    for thread in threads:
        thread.join()
    # Connections break when a server crashes.
    del problems[before:]
    server.start()
    everything_works(f"after crash {round_number + 1}")
delete_all("after the crashes")

for name, count in sorted(seen.items()):
    print(f"{count:7} {name}" + (f"   slowest {slowest[name] * 1000:.0f} ms" if name in slowest else ""))
if server.process:
    server.process.terminate()
    server.process.wait(30)
print("\n".join(f"PROBLEM {problem}" for problem in problems[:20]) or "ok    no problems")
sys.exit(bool(problems))
