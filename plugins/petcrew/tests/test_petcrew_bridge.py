from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
from pathlib import Path
import tempfile
import threading
import unittest
from io import StringIO
from unittest import mock
from urllib.error import HTTPError, URLError
from urllib.request import ProxyHandler


BRIDGE_PATH = Path(__file__).parents[1] / "scripts" / "petcrew_bridge.py"
SPEC = importlib.util.spec_from_file_location("petcrew_bridge", BRIDGE_PATH)
assert SPEC is not None and SPEC.loader is not None
bridge = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bridge)


class PetCrewBridgeTests(unittest.TestCase):
    def _resolution_fixture(self):
        thread_id = "thread-1"
        generation = "a" * 64
        items = [{"call_id": "call-a", "index": 0}]
        digest = "b" * 64
        args = {"thread_id": thread_id, "items": items, "evidence_digest": digest}
        preview = {
            "thread_id": thread_id,
            "generation": generation,
            "pending": [{"call_id": "call-a", "index": 0}, {"call_id": "call-b", "index": 0}],
            "archived": [],
        }
        archived_record = {
            "thread_id": thread_id, "generation": generation,
            "item": {"call_id": "call-a", "index": 0},
            "reason": "superseded", "authority": "user_reviewed", "evidence_digest": digest,
        }
        posted = {
            "thread_id": thread_id,
            "generation": generation,
            "pending": [{"call_id": "call-b", "index": 0}],
            "archived": [archived_record],
        }
        return args, preview, posted

    def test_resolve_answered_inputs_archives_exact_selection_and_preserves_neighbor(self) -> None:
        args, preview, posted = self._resolution_fixture()
        replies = [preview, posted]
        requests = []

        class Response:
            status = 200

            def __init__(self, body):
                self.body = json.dumps(body).encode("utf-8")

            def __enter__(self):
                return self

            def __exit__(self, *_args):
                return None

            def read(self, limit):
                return self.body[:limit]

        def fake_open(request, timeout):
            requests.append((request, timeout))
            return Response(replies.pop(0))

        with mock.patch.object(bridge, "discover_connection", return_value=("http://127.0.0.1:4099", "t" * 64)), \
             mock.patch.object(bridge, "_open_core_request", side_effect=fake_open):
            result = bridge.resolve_answered_inputs(args)

        self.assertEqual(result["resolution"], "resolved")
        self.assertEqual(result["thread_id"], "thread-1")
        self.assertEqual(result["resolved"], args["items"])
        self.assertEqual(result["already_resolved"], [])
        self.assertEqual([request[0].get_method() for request in requests], ["GET", "POST"])
        self.assertEqual([request[1] for request in requests], [0.75, 0.75])
        self.assertEqual(requests[0][0].get_header("Authorization"), f"Bearer {'t' * 64}")
        body = json.loads(requests[1][0].data)
        self.assertEqual(body["items"], args["items"])
        self.assertEqual(body["reason"], "superseded")
        self.assertEqual(body["authority"], "user_reviewed")
        self.assertEqual(body["evidence_digest"], args["evidence_digest"])
        self.assertEqual(posted["pending"], [{"call_id": "call-b", "index": 0}])
        self.assertNotIn("answer", json.dumps(body))

    def test_resolve_answered_inputs_exact_replay_skips_archive_post(self) -> None:
        args, preview, _posted = self._resolution_fixture()
        preview["pending"] = [{"call_id": "call-b", "index": 0}]
        preview["archived"] = [{
            "thread_id": "thread-1", "generation": "a" * 64,
            "item": {"call_id": "call-a", "index": 0},
        }]

        class Response:
            status = 200
            def __enter__(self): return self
            def __exit__(self, *_args): return None
            def read(self, limit): return json.dumps(preview).encode()[:limit]

        with mock.patch.object(bridge, "discover_connection", return_value=("http://127.0.0.1:4099", "t" * 64)), \
             mock.patch.object(bridge, "_open_core_request", return_value=Response()) as request:
            result = bridge.resolve_answered_inputs(args)

        self.assertEqual(result["resolution"], "already_resolved")
        self.assertEqual(result["already_resolved"], args["items"])
        request.assert_called_once()

    def test_resolve_answered_inputs_rejects_invalid_unknown_and_duplicate_targets_before_post(self) -> None:
        args, preview, _posted = self._resolution_fixture()
        malformed = [
            {**args, "extra": True},
            {**args, "thread_id": " "},
            {**args, "items": [{"call_id": "x", "index": True}]},
            {**args, "items": [{"call_id": "x", "index": 32}]},
            {**args, "items": args["items"] * 2},
            {**args, "evidence_digest": "g" * 64},
        ]
        for invalid in malformed:
            with self.subTest(invalid=invalid):
                with mock.patch.object(bridge, "discover_connection") as discover:
                    result = bridge.resolve_answered_inputs(invalid)
                self.assertEqual(result["resolution"], "failure")
                discover.assert_not_called()

        preview["thread_id"] = "foreign-thread"
        class Response:
            status = 200
            def __enter__(self): return self
            def __exit__(self, *_args): return None
            def read(self, limit): return json.dumps(preview).encode()[:limit]
        with mock.patch.object(bridge, "discover_connection", return_value=("http://127.0.0.1:4099", "t" * 64)), \
             mock.patch.object(bridge, "_open_core_request", return_value=Response()) as request:
            result = bridge.resolve_answered_inputs(args)
        self.assertEqual(result["code"], "invalid_core_response")
        request.assert_called_once()

        args, preview, _posted = self._resolution_fixture()
        preview["pending"] = [{"call_id": "other", "index": 0}]
        with mock.patch.object(bridge, "discover_connection", return_value=("http://127.0.0.1:4099", "t" * 64)), \
             mock.patch.object(bridge, "_open_core_request", return_value=Response()) as request:
            result = bridge.resolve_answered_inputs(args)
        self.assertEqual(result["code"], "target_not_pending")
        request.assert_called_once()

    def test_resolver_rejects_incomplete_archive_confirmation(self) -> None:
        for defect in ("generation", "selected_still_pending", "neighbor_removed", "archive_missing"):
            with self.subTest(defect=defect):
                args, preview, posted = self._resolution_fixture()
                if defect == "generation":
                    posted["generation"] = "c" * 64
                elif defect == "selected_still_pending":
                    posted["pending"].extend(args["items"])
                elif defect == "neighbor_removed":
                    posted["pending"] = []
                else:
                    posted["archived"] = []
                with mock.patch.object(bridge, "discover_connection", return_value=("http://127.0.0.1:4099", "t" * 64)), \
                     mock.patch.object(bridge, "_core_json_request", side_effect=[preview, posted]) as request:
                    result = bridge.resolve_answered_inputs(args)
                self.assertEqual(result["code"], "archive_confirmation_mismatch")
                self.assertEqual(request.call_count, 2)

    def test_resolver_mixed_unknown_selection_leaves_known_neighbor_pending(self) -> None:
        args, preview, _posted = self._resolution_fixture()
        args["items"].append({"call_id": "unknown", "index": 0})
        with mock.patch.object(bridge, "discover_connection", return_value=("http://127.0.0.1:4099", "t" * 64)), \
             mock.patch.object(bridge, "_core_json_request", return_value=preview) as request:
            result = bridge.resolve_answered_inputs(args)
        self.assertEqual(result["code"], "target_not_pending")
        request.assert_called_once()
        self.assertEqual(preview["pending"][0], {"call_id": "call-a", "index": 0})

    def test_resolve_answered_inputs_failures_are_explicit_and_do_not_retry(self) -> None:
        args, _preview, _posted = self._resolution_fixture()
        cases = [
            (HTTPError("http://127.0.0.1", 401, "unauthorized", {}, None), "unauthorized"),
            (HTTPError("http://127.0.0.1", 409, "conflict", {}, None), "conflict"),
            (HTTPError("http://127.0.0.1", 500, "storage", {}, None), "core_storage_error"),
            (URLError("offline"), "network_error"),
        ]
        for error, expected in cases:
            with self.subTest(code=expected):
                with mock.patch.object(bridge, "discover_connection", return_value=("http://127.0.0.1:4099", "t" * 64)), \
                     mock.patch.object(bridge, "_open_core_request", side_effect=error) as request:
                    result = bridge.resolve_answered_inputs(args)
                self.assertEqual(result["resolution"], "failure")
                self.assertEqual(result["code"], expected)
                self.assertEqual(result["thread_id"], "thread-1")
                request.assert_called_once()

        with mock.patch.object(bridge, "discover_connection", return_value=None):
            unavailable = bridge.resolve_answered_inputs(args)
        self.assertEqual(unavailable["code"], "connection_unavailable")

    def test_resolver_disables_proxy_and_rejects_redirect_without_forwarding(self) -> None:
        args, _preview, _posted = self._resolution_fixture()
        opened = []
        captured_handlers = []

        class RedirectOpener:
            def open(self, request, timeout):
                opened.append((request, timeout))
                raise HTTPError(
                    request.full_url, 302, "redirect", {"Location": "http://127.0.0.1:4999/other"}, None
                )

        def fake_build_opener(*handlers):
            captured_handlers.extend(handlers)
            return RedirectOpener()

        with mock.patch.object(bridge, "discover_connection", return_value=("http://127.0.0.1:4099", "t" * 64)), \
             mock.patch.object(bridge, "build_opener", side_effect=fake_build_opener):
            result = bridge.resolve_answered_inputs(args)

        self.assertEqual(result["resolution"], "failure")
        self.assertEqual(result["code"], "core_http_error")
        self.assertEqual(len(opened), 1)
        self.assertEqual(opened[0][1], 0.75)
        proxy_handlers = [handler for handler in captured_handlers if isinstance(handler, ProxyHandler)]
        self.assertEqual(len(proxy_handlers), 1)
        self.assertEqual(proxy_handlers[0].proxies, {})
        self.assertTrue(any(isinstance(handler, bridge._NoRedirectHandler) for handler in captured_handlers))

    def test_resolve_tool_schema_rpc_and_cli_preserve_legacy_status_path(self) -> None:
        listed = bridge.handle_rpc({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
        self.assertEqual(
            [tool["name"] for tool in listed["result"]["tools"]],
            [bridge.TOOL_NAME, bridge.RESOLVE_INPUT_TOOL_NAME],
        )
        self.assertFalse(bridge.TOOL_SCHEMA["inputSchema"]["additionalProperties"])
        self.assertFalse(bridge.RESOLVE_TOOL_SCHEMA["inputSchema"]["additionalProperties"])
        args, _preview, _posted = self._resolution_fixture()
        with mock.patch.object(bridge, "resolve_answered_inputs", return_value={"resolution": "failure", "code": "network_error"}):
            reply = bridge.handle_rpc({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": bridge.RESOLVE_INPUT_TOOL_NAME, "arguments": args},
            })
        self.assertTrue(reply["result"]["isError"])
        self.assertEqual(reply["result"]["structuredContent"]["resolution"], "failure")

        output = StringIO()
        with mock.patch.object(bridge, "resolve_answered_inputs", return_value={
            "resolution": "resolved", "thread_id": "thread-1", "resolved": args["items"],
        }) as resolver:
            code = bridge.run_resolve_answered(StringIO(json.dumps(args)), output)
        resolver.assert_called_once_with(args)
        self.assertEqual(code, 0)
        self.assertEqual(json.loads(output.getvalue())["resolution"], "resolved")

        captured = []
        legacy = bridge.handle_rpc({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": bridge.TOOL_NAME, "arguments": {"status": "working", "task_title": "Task"}},
        }, reporter=lambda event: captured.append(event) is None)
        self.assertTrue(legacy["result"]["structuredContent"]["delivered"])
        self.assertEqual(len(captured), 1)

    def test_hook_never_transmits_prompt_or_tool_payload(self) -> None:
        secret = "sk-super-secret-value"
        prompt_event = bridge.event_from_hook(
            {
                "hook_event_name": "UserPromptSubmit",
                "session_id": "session-1",
                "turn_id": "turn-1",
                "prompt": f"private {secret}",
            }
        )
        tool_event = bridge.event_from_hook(
            {
                "hook_event_name": "PreToolUse",
                "session_id": "session-1",
                "turn_id": "turn-1",
                "tool_name": "Bash",
                "tool_input": {"command": f"echo {secret}"},
            }
        )
        serialized = json.dumps([prompt_event, tool_event], ensure_ascii=False)
        self.assertNotIn(secret, serialized)
        self.assertNotIn("echo", serialized)
        self.assertIsNone(tool_event)

    def test_subagent_requires_stable_id_and_keeps_parent(self) -> None:
        base = {
            "hook_event_name": "SubagentStart",
            "session_id": "session-1",
            "turn_id": "turn-1",
        }
        self.assertIsNone(bridge.event_from_hook(base))
        event = bridge.event_from_hook({**base, "agent_id": "child-7"})
        self.assertTrue(event["agent_id"].startswith("agent:"))
        self.assertTrue(event["parent_agent_id"].startswith("turn:"))
        self.assertNotIn("child-7", event["agent_id"])
        self.assertNotIn("turn-1", event["parent_agent_id"])

    def test_request_user_input_is_attention_not_generic_activity(self) -> None:
        event = bridge.event_from_hook(
            {
                "hook_event_name": "PreToolUse",
                "session_id": "session-1",
                "turn_id": "turn-1",
                "tool_name": "request_user_input",
            }
        )

        self.assertEqual(event["event_type"], "agent.attention_requested")
        self.assertEqual(event["payload"]["phase"], "waiting_input")
        self.assertEqual(event["payload"]["attention"]["kind"], "input")
        self.assertEqual(event["payload"]["current_action"], "Ждёт выбора")

    def test_hook_hashes_identity_and_keeps_only_project_name(self) -> None:
        event = bridge.event_from_hook(
            {
                "hook_event_name": "UserPromptSubmit",
                "session_id": "private-session",
                "turn_id": "private-turn",
                "cwd": r"C:\\Demo\\Store\\retail_report",
            }
        )
        serialized = json.dumps(event, ensure_ascii=False)
        self.assertNotIn("private-session", serialized)
        self.assertNotIn("private-turn", serialized)
        self.assertNotIn(r"C:\\Demo\\Store", serialized)
        self.assertEqual(event["payload"]["project"]["name"], "retail_report")
        self.assertIsNone(event["payload"]["project"]["path"])

    def test_registry_atomically_keeps_only_latest_event_per_agent(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            base = {
                "session_id": "session-1",
                "turn_id": "turn-1",
                "cwd": r"C:\\Demo\\PetCrew",
            }
            started = bridge.event_from_hook({**base, "hook_event_name": "UserPromptSubmit"})
            self.assertTrue(bridge.persist_registry_event(started, data_dir=root))
            files = list((root / bridge.REGISTRY_FOLDER).glob("*.json"))
            self.assertEqual(len(files), 1)

            waiting = bridge.event_from_hook(
                {
                    **base,
                    "hook_event_name": "PreToolUse",
                    "tool_name": "request_user_input",
                }
            )
            self.assertTrue(bridge.persist_registry_event(waiting, data_dir=root))
            files = list((root / bridge.REGISTRY_FOLDER).glob("*.json"))
            self.assertEqual(len(files), 1)
            persisted = json.loads(files[0].read_text(encoding="utf-8"))
            self.assertEqual(persisted["event_id"], waiting["event_id"])
            self.assertEqual(persisted["payload"]["current_action"], "Ждёт выбора")
            self.assertNotIn("session-1", files[0].name)

    def test_request_user_input_output_resumes_working(self) -> None:
        event = bridge.event_from_hook(
            {
                "hook_event_name": "PostToolUse",
                "session_id": "session-1",
                "turn_id": "turn-1",
                "tool_name": "request_user_input",
                "tool_input": {"questions": "PRIVATE"},
                "tool_response": {"answer": "PRIVATE"},
            }
        )

        self.assertEqual(event["event_type"], "agent.activity")
        self.assertEqual(event["payload"]["phase"], "working")
        self.assertEqual(event["payload"]["current_action"], "Продолжает работу")
        self.assertNotIn("PRIVATE", json.dumps(event, ensure_ascii=False))

    def test_explicit_progress_is_preserved(self) -> None:
        event = bridge.event_from_report(
            {
                "status": "progress",
                "task_title": "Проверка файлов",
                "agent_id": "worker-2",
                "parent_agent_id": "root",
                "action": "Проверяет второй пакет",
                "current": 4,
                "total": 10,
            }
        )
        self.assertEqual(event["event_type"], "agent.progress")
        self.assertEqual(event["payload"]["progress"]["current"], 4)
        self.assertEqual(event["payload"]["progress"]["total"], 10)
        self.assertEqual(event["payload"]["progress"]["source"], "explicit")

    def test_update_plan_hook_keeps_only_status_counts(self) -> None:
        event = bridge.event_from_hook(
            {
                "hook_event_name": "PreToolUse",
                "session_id": "session-1",
                "turn_id": "turn-1",
                "tool_name": "update_plan",
                "tool_input": {
                    "explanation": "private explanation",
                    "plan": [
                        {"step": "private completed step", "status": "completed"},
                        {"step": "private active step", "status": "in_progress"},
                    ],
                },
            }
        )
        self.assertEqual(event["event_type"], "agent.progress")
        self.assertEqual(event["payload"]["progress"]["current"], 1)
        self.assertEqual(event["payload"]["progress"]["total"], 2)
        serialized = json.dumps(event, ensure_ascii=False)
        self.assertNotIn("private", serialized)

    def test_partial_or_invalid_progress_is_rejected(self) -> None:
        with self.assertRaises(ValueError):
            bridge.event_from_report(
                {"status": "progress", "task_title": "Task", "current": 1}
            )
        with self.assertRaises(ValueError):
            bridge.event_from_report(
                {"status": "progress", "task_title": "Task", "current": 3, "total": 2}
            )

    def test_rpc_lists_and_calls_one_tool(self) -> None:
        listed = bridge.handle_rpc({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
        self.assertEqual(
            [tool["name"] for tool in listed["result"]["tools"]],
            [bridge.TOOL_NAME, bridge.RESOLVE_INPUT_TOOL_NAME],
        )
        captured = []
        called = bridge.handle_rpc(
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": bridge.TOOL_NAME,
                    "arguments": {"status": "working", "task_title": "Task", "action": "Checks"},
                },
            },
            reporter=lambda event: captured.append(event) is None,
        )
        self.assertTrue(called["result"]["structuredContent"]["delivered"])
        self.assertEqual(len(captured), 1)

    def test_local_hub_discovery_and_authorized_post(self) -> None:
        received: list[tuple[str | None, dict]] = []

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(length))
                received.append((self.headers.get("Authorization"), body))
                self.send_response(202)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"revision":1}')

            def log_message(self, _format: str, *_args: object) -> None:
                return

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                token = "a" * 64
                secret = root / "hub-secret.txt"
                secret.write_text(token, encoding="utf-8")
                (root / "hub-runtime.json").write_text(
                    json.dumps(
                        {
                            "endpoint": f"http://127.0.0.1:{server.server_port}",
                            "protocol_version": "1.0",
                            "process_id": 1,
                            "secret_file": str(secret),
                        }
                    ),
                    encoding="utf-8",
                )
                event = bridge.event_from_report({"status": "started", "task_title": "Task"})
                self.assertTrue(bridge.post_event(event, data_dir=root))
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)
        self.assertEqual(received[0][0], f"Bearer {'a' * 64}")
        self.assertEqual(received[0][1]["provider"], "codex")

    def test_remote_runtime_endpoint_is_rejected_without_network(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            secret = root / "hub-secret.txt"
            secret.write_text("a" * 64, encoding="utf-8")
            (root / "hub-runtime.json").write_text(
                json.dumps(
                    {
                        "endpoint": "https://example.com",
                        "protocol_version": "1.0",
                        "secret_file": str(secret),
                    }
                ),
                encoding="utf-8",
            )
            self.assertIsNone(bridge.discover_connection(root))


if __name__ == "__main__":
    unittest.main()
