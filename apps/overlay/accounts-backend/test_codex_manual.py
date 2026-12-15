import json
import queue
import tempfile
import threading
import unittest
from pathlib import Path

from codex_manual import CodexManual, CodexManualError, GREETING


class _Stdout:
    def __init__(self):
        self.items = queue.Queue()

    def __iter__(self):
        while True:
            item = self.items.get()
            if item is None:
                return
            yield item

    def readline(self, size=-1):
        item = self.items.get()
        if item is None:
            return ""
        return item if size < 0 else item[:size]


class _Stdin:
    def __init__(self, owner):
        self.owner = owner
        self.buffer = ""

    def write(self, value):
        self.buffer += value
        while "\n" in self.buffer:
            line, self.buffer = self.buffer.split("\n", 1)
            if line:
                self.owner.receive(json.loads(line))

    def flush(self):
        pass


class _FakeProcess:
    def __init__(self, *, identity="owner@example", tool_activity=False, identity_changes=False, initialize_error=False):
        self.stdout = _Stdout()
        self.stdin = _Stdin(self)
        self.identity = identity
        self.tool_activity = tool_activity
        self.identity_changes = identity_changes
        self.initialize_error = initialize_error
        self.account_reads = 0
        self.requests = []
        self.cwd = None
        self.running = True
        self.cwd_exists_when_terminated = None
        self.stdout.items.put(json.dumps({"method": "initialized"}) + "\n")

    def receive(self, request):
        self.requests.append(request)
        method = request.get("method")
        params = request.get("params", {})
        result = {}
        if method == "initialize" and self.initialize_error:
            self.stdout.items.put(json.dumps({"id": request["id"], "error": {"code": -1, "message": "fixture"}}) + "\n")
            return
        elif method == "account/read":
            self.account_reads += 1
            current = self.identity
            if self.identity_changes and self.account_reads > 1:
                current = "changed@example"
            result = {"account": {"type": "chatgpt", "email": current, "planType": "pro"}, "requiresOpenaiAuth": False}
        elif method == "account/rateLimits/read":
            result = {"accountId": "fixture-account-id", "rateLimits": {}}
        elif method == "model/list":
            result = {"data": [{"id": "model-fixture-id", "model": "gpt-6.1-sol", "displayName": "GPT 6.1 Sol", "hidden": False}], "nextCursor": None}
        elif method == "thread/start":
            result = {"thread": {"id": "thread-fixture", "ephemeral": True}}
        elif method == "turn/start":
            turn_id = "turn-fixture"
            if self.tool_activity:
                self.stdout.items.put(json.dumps({"method": "item/started", "params": {"threadId": "thread-fixture", "turnId": turn_id, "item": {"type": "commandExecution", "id": "tool"}}}) + "\n")
            else:
                self.stdout.items.put(json.dumps({"method": "item/completed", "params": {"threadId": "thread-fixture", "turnId": turn_id, "item": {"type": "agentMessage", "text": "Привет!"}}}) + "\n")
                self.stdout.items.put(json.dumps({"method": "turn/completed", "params": {"threadId": "thread-fixture", "turn": {"id": turn_id, "status": "completed"}}}) + "\n")
            result = {"turn": {"id": turn_id, "status": "inProgress", "items": []}}
        elif method == "turn/interrupt":
            result = {}
        if "id" in request:
            self.stdout.items.put(json.dumps({"id": request["id"], "result": result}) + "\n")

    def poll(self):
        return None if self.running else 0

    def terminate(self):
        self.cwd_exists_when_terminated = Path(self.cwd).exists()
        self.running = False
        self.stdout.items.put(None)

    def kill(self):
        self.terminate()

    def wait(self, timeout=None):
        self.running = False
        return 0


class CodexManualTests(unittest.TestCase):
    def make_adapter(self, **kwargs):
        processes = []

        def popen(command, **options):
            process = _FakeProcess(**kwargs)
            process.command = command
            process.cwd = options["cwd"]
            process.stderr = options["stderr"]
            processes.append(process)
            return process

        adapter = CodexManual(executable_resolver=lambda: "codex.exe", popen=popen)
        return adapter, processes

    def test_catalog_is_official_read_only_and_has_no_default_selection(self):
        adapter, processes = self.make_adapter()
        models = adapter.model_options("owner@example", "codex:fixture-account-id")
        self.assertEqual(models, [{"id": "gpt-6.1-sol", "label": "GPT 6.1 Sol"}])
        calls = [entry["method"] for entry in processes[0].requests]
        self.assertEqual(calls, ["initialize", "initialized", "account/read", "account/rateLimits/read", "model/list", "account/read"])
        self.assertTrue(all(entry["params"].get("refreshToken") is False for entry in processes[0].requests if entry["method"] == "account/read"))
        self.assertTrue(processes[0].cwd_exists_when_terminated)
        self.assertFalse(Path(processes[0].cwd).exists())

    def test_manual_turn_is_one_ephemeral_readonly_call_and_checks_identity(self):
        adapter, processes = self.make_adapter()
        self.assertEqual(adapter.greet("owner@example", "codex:fixture-account-id", "gpt-6.1-sol"), "Привет!")
        process = processes[0]
        calls = [entry["method"] for entry in process.requests]
        self.assertEqual(calls.count("turn/start"), 1)
        self.assertEqual(calls.count("thread/start"), 1)
        self.assertEqual(calls.count("account/read"), 2)
        self.assertEqual(calls.count("account/rateLimits/read"), 2)
        thread = next(entry["params"] for entry in process.requests if entry["method"] == "thread/start")
        self.assertEqual(thread["approvalPolicy"], "never")
        self.assertEqual(thread["sandbox"], "read-only")
        self.assertEqual(thread["environments"], [])
        self.assertTrue(thread["ephemeral"])
        self.assertFalse(thread["allowProviderModelFallback"])
        turn = next(entry["params"] for entry in process.requests if entry["method"] == "turn/start")
        self.assertEqual(turn["approvalPolicy"], "never")
        self.assertEqual(turn["sandboxPolicy"], {"type": "readOnly", "networkAccess": False})
        self.assertEqual(turn["environments"], [])
        self.assertEqual(turn["input"], [{"type": "text", "text": GREETING}])
        self.assertEqual(process.stderr, __import__("subprocess").DEVNULL)
        self.assertTrue(process.cwd_exists_when_terminated)
        self.assertFalse(Path(process.cwd).exists())

    def test_catalog_and_turn_require_exact_identity(self):
        adapter, _processes = self.make_adapter(identity="other@example")
        with self.assertRaises(CodexManualError) as caught:
            adapter.model_options("owner@example", "codex:fixture-account-id")
        self.assertEqual(caught.exception.code, "account_identity_changed")

        adapter, _processes = self.make_adapter(identity_changes=True)
        with self.assertRaises(CodexManualError) as caught:
            adapter.greet("owner@example", "codex:fixture-account-id", "gpt-6.1-sol")
        self.assertEqual(caught.exception.code, "account_identity_changed")

    def test_unknown_model_and_tool_activity_are_blocked(self):
        adapter, processes = self.make_adapter()
        with self.assertRaises(CodexManualError) as caught:
            adapter.greet("owner@example", "codex:fixture-account-id", "unlisted-model")
        self.assertEqual(caught.exception.code, "model_not_allowed")
        self.assertNotIn("thread/start", [entry["method"] for entry in processes[0].requests])

        adapter, processes = self.make_adapter(tool_activity=True)
        with self.assertRaises(CodexManualError) as caught:
            adapter.greet("owner@example", "codex:fixture-account-id", "gpt-6.1-sol")
        self.assertEqual(caught.exception.code, "codex_tool_activity_blocked")
        self.assertIn("turn/interrupt", [entry["method"] for entry in processes[0].requests])

    def test_initialize_error_closes_owned_process(self):
        adapter, processes = self.make_adapter(initialize_error=True)
        with self.assertRaises(CodexManualError) as caught:
            adapter.model_options("owner@example", "codex:fixture-account-id")
        self.assertEqual(caught.exception.code, "codex_request_failed")
        self.assertFalse(processes[0].running)
        self.assertTrue(processes[0].cwd_exists_when_terminated)
        self.assertFalse(Path(processes[0].cwd).exists())
        self.assertTrue(processes[0].cwd_exists_when_terminated)
        self.assertFalse(Path(processes[0].cwd).exists())


if __name__ == "__main__":
    unittest.main()
