"""Runs against a real server with the fake backend. Start them with sdk/test.sh."""

import json
import os
import socket
import subprocess
import sys
import threading
import unittest

from bloodbox import Bloodbox, BloodboxError, Secret
from bloodbox.mcp import answer


class Client(unittest.TestCase):
    def setUp(self) -> None:
        self.server = Bloodbox()

    def tearDown(self) -> None:
        for sandbox in self.server.list():
            sandbox.delete()
        for snapshot in self.server.snapshots():
            self.server.delete_snapshot(snapshot)

    def test_a_sandbox_can_be_used_and_is_deleted_at_the_end(self) -> None:
        with self.server.create(name="demo", memory_mb=256, timeout_minutes=5) as sandbox:
            self.assertEqual((sandbox.name, sandbox.state), ("demo", "running"))
            result = sandbox.run("echo hi", env={"A": "b"})
            self.assertEqual((result.stdout, result.exit_code), ("fake: echo hi\n", 0))
            sandbox.write("/work/a b.txt", "héllo")
            self.assertEqual(sandbox.read_text("/work/a b.txt"), "héllo")
            self.assertEqual([entry.name for entry in sandbox.list_files("/work")], ["a b.txt"])
            program = sandbox.start("serve")
            self.assertEqual("".join(sandbox.follow(program)), "fake: serve\n")
            self.assertEqual(sandbox.programs(), [program])
            link = sandbox.share(8000)
            self.assertIn(".preview.localhost", link)
            sandbox.unshare(8000)
            before = sandbox.expires_at
            self.assertGreater(sandbox.extend(60).expires_at, before)
        self.assertEqual(self.server.list(), [])

    def test_saving_and_copying(self) -> None:
        sandbox = self.server.create()
        sandbox.write("/work/mark", b"1")
        self.assertEqual(sandbox.pause().state, "paused")
        with self.assertRaises(BloodboxError) as refused:
            sandbox.run("ls")
        self.assertEqual((refused.exception.status, refused.exception.code), (409, "paused"))
        self.assertEqual(sandbox.resume(5).state, "running")
        self.assertFalse(sandbox.data["pause_on_timeout"])
        self.assertTrue(self.server.create(pause_on_timeout=True).data["pause_on_timeout"])
        snapshot = sandbox.snapshot("ready")
        copies = [*sandbox.fork(2, name="copy"), self.server.create(snapshot=snapshot)]
        self.assertEqual([copy.read("/work/mark") for copy in copies], [b"1"] * 3)
        self.assertEqual(self.server.snapshots(), [snapshot])

    def test_secrets_are_never_shown(self) -> None:
        secret = Secret("api.test.com", "X-Key", "hunter2")
        sandbox = self.server.create(allow_hosts=["*.pypi.org"], secrets=[secret])
        self.assertEqual(sandbox.data["allow_hosts"], ["*.pypi.org"])
        plain = self.server.create(allow_hosts=["a.com"])
        self.assertEqual(plain.snapshot().allow_hosts, ["a.com"])
        self.assertNotIn("hunter2", repr(secret) + json.dumps(sandbox.data))

    def test_mistakes(self) -> None:
        with self.assertRaises(BloodboxError) as wrong:
            Bloodbox(api_key="wrong").list()
        self.assertEqual(wrong.exception.code, "unauthorized")
        with self.assertRaises(ValueError):
            Bloodbox("http://example.com", "key")
        self.server.get(self.server.create().id).delete()
        with self.assertRaises(BloodboxError) as missing:
            self.server.get("missing")
        self.assertEqual(missing.exception.code, "not_found")

    def test_a_broken_answer_is_only_a_tool_error(self) -> None:
        with socket.create_server(("127.0.0.1", 0)) as listener:
            def cut_off() -> None:
                connection, _ = listener.accept()
                with connection:
                    connection.recv(65536)
                    connection.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n[")

            thread = threading.Thread(target=cut_off)
            thread.start()
            server = Bloodbox(f"http://127.0.0.1:{listener.getsockname()[1]}", "key")
            request = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_sandboxes"}}
            reply = answer(server, request)
            thread.join()
        assert reply is not None
        self.assertTrue(reply["result"]["isError"])

    def test_an_agent_can_use_it_over_mcp(self) -> None:
        agent = subprocess.Popen(
            [sys.executable, "-m", "bloodbox.mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=os.environ
        )
        assert agent.stdin and agent.stdout
        count = 0

        def ask(method: str, params: object) -> dict:
            nonlocal count
            count += 1
            agent.stdin.write(json.dumps({"jsonrpc": "2.0", "id": count, "method": method, "params": params}) + "\n")
            agent.stdin.flush()
            reply = json.loads(agent.stdout.readline())
            self.assertEqual(reply["id"], count)
            return reply

        def use(tool: str, **args: object) -> tuple[str, bool]:
            result = ask("tools/call", {"name": tool, "arguments": args})["result"]
            return result["content"][0]["text"], result["isError"]

        started = ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}})
        self.assertEqual(started["result"]["protocolVersion"], "2025-06-18")
        agent.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\nnonsense\n')
        agent.stdin.flush()
        self.assertEqual(json.loads(agent.stdout.readline())["error"]["code"], -32700)
        tools = ask("tools/list", {})["result"]["tools"]
        self.assertIn("run_command", [tool["name"] for tool in tools])
        sandbox = json.loads(use("create_sandbox", name="agent")[0])["id"]
        self.assertEqual(json.loads(use("run_command", sandbox_id=sandbox, command="ls")[0])["stdout"], "fake: ls\n")
        self.assertEqual(use("write_file", sandbox_id=sandbox, path="/work/x", content="1"), ("written", False))
        self.assertEqual(use("read_file", sandbox_id=sandbox, path="/work/x"), ("1", False))
        self.assertEqual(json.loads(use("start_program", sandbox_id=sandbox, command="serve")[0])["id"], 1)
        self.assertEqual(json.loads(use("read_program_output", sandbox_id=sandbox, program_id=1)[0])["output"], "fake: serve\n")
        self.assertTrue(use("read_file", sandbox_id=sandbox, path="/nope")[1])
        self.assertTrue(use("run_command", sandbox_id=sandbox)[1])
        self.assertEqual(ask("tools/call", {"name": "nope"})["error"]["code"], -32602)
        self.assertEqual(ask("nope", {})["error"]["code"], -32601)
        # Nothing that a client sends may end the server or change a file by accident.
        for params in ([1], "x", 5, {"name": []}, {"name": "read_file", "arguments": [1]}):
            for method in ("tools/call", "initialize") if not isinstance(params, dict) else ("tools/call",):
                self.assertEqual(ask(method, params)["error"]["code"], -32602)
        self.assertTrue(use("write_file", sandbox_id=sandbox, path="/work/x", content=None)[1])
        self.assertTrue(use("create_sandbox", cpus=True)[1])
        self.assertTrue(use("create_sandbox", allow_hosts=[1])[1])
        self.assertEqual(use("read_file", sandbox_id=sandbox, path="/work/x"), ("1", False))
        agent.stdin.write('[{"jsonrpc":"2.0","id":"a","method":"ping"},{"jsonrpc":"2.0","method":"x"},7]\n')
        agent.stdin.flush()
        batch = json.loads(agent.stdout.readline())
        self.assertEqual([one["id"] for one in batch], ["a", None])
        for _ in range(2):
            self.assertEqual(use("delete_sandbox", sandbox_id=sandbox), ("deleted", False))
        self.assertTrue(use("list_files", sandbox_id=sandbox, path="/work")[1])
        agent.stdin.close()
        self.assertEqual(agent.wait(10), 0)
        agent.stdout.close()


if __name__ == "__main__":
    unittest.main()
