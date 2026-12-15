from __future__ import annotations

import base64
import importlib.util
import json
import http.client
import socket
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from pathlib import Path
from unittest import mock
from test_mika_source_intake import IntakeFixture, event


SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
import opencode_bridge as bridge_module

SPEC = importlib.util.spec_from_file_location(
    "codex_reader_server_test",
    SCRIPTS / "codex_reader_server.py",
)
assert SPEC and SPEC.loader
server_module = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = server_module
SPEC.loader.exec_module(server_module)


THREAD_ID = "01a00000-0000-7000-8000-bde56cf77467"


class CodexReaderServerTests(unittest.TestCase):
    def test_plugin_manifest_uses_shared_authenticated_reader(self) -> None:
        manifest = json.loads((SCRIPTS.parent / ".mcp.json").read_text(encoding="utf-8"))
        connection = manifest["mcpServers"]["opencode_bridge"]
        self.assertEqual(connection["type"], "http")
        self.assertEqual(connection["url"], "http://127.0.0.1:4099/mcp")
        self.assertEqual(connection["bearer_token_env_var"], "OPENCODE_BRIDGE_PASSWORD")
        self.assertNotIn("command", connection)
        self.assertNotIn("http_headers", connection)

    def setUp(self) -> None:
        self.password = "test-password"
        self.server = server_module.create_codex_reader_server(
            self.password,
            bridge_module.handle_rpc,
            port=0,
        )
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.base_url = f"http://127.0.0.1:{self.server.server_port}"

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)

    def _authorization(self) -> str:
        encoded = base64.b64encode(
            f"opencode:{self.password}".encode("utf-8")
        ).decode("ascii")
        return f"Basic {encoded}"

    def test_monitor_health_only_exposes_generic_contract(self):
        for result in (True, False, RuntimeError("private detail")):
            self.server.opencode_health_probe = mock.Mock(side_effect=[result])
            with urllib.request.urlopen(self.base_url + "/health", timeout=2) as response:
                self.assertEqual(json.load(response), {
                    "healthy": result is True, "relay_ready": True, "opencode_ready": result is True,
                    "service": "codex-return-reader", "protocol_version": 1, "pickup_protocol_version": 1
                })

    def test_anchor_endpoint_requires_auth_and_returns_reader_result(self) -> None:
        payload = json.dumps({"thread_id": THREAD_ID}).encode("utf-8")
        unauthorized = urllib.request.Request(
            self.base_url + "/v1/codex/anchor",
            data=payload,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with self.assertRaises(urllib.error.HTTPError) as denied:
            urllib.request.urlopen(unauthorized, timeout=2)
        self.assertEqual(denied.exception.code, 401)

        anchor = {"turn_id": "turn", "item_hashes": {}}
        authorized = urllib.request.Request(
            self.base_url + "/v1/codex/anchor",
            data=payload,
            headers={
                "Authorization": self._authorization(),
                "Content-Type": "application/json",
            },
            method="POST",
        )
        with mock.patch.object(
            server_module,
            "capture_thread_anchor",
            return_value=anchor,
        ) as capture, urllib.request.urlopen(authorized, timeout=2) as response:
            result = json.loads(response.read().decode("utf-8"))
        self.assertEqual(result["result"], anchor)
        capture.assert_called_once_with(THREAD_ID)

    def test_pickup_endpoints_require_auth_and_preserve_exact_identity(self) -> None:
        source = "01a00000-0000-7000-8000-dc670399ebf7"
        args = dict(thread_id=THREAD_ID, target_thread_id=THREAD_ID,
                    source_thread_id=source, workspace="fixture",
                    completion_id="completion:" + "a" * 64)
        for path in ("/v1/codex/return/read", "/v1/codex/return/accept", "/v1/codex/returns/list"):
            request = urllib.request.Request(self.base_url + path,
                data=None, method="POST")
            with self.assertRaises(urllib.error.HTTPError) as denied:
                urllib.request.urlopen(request, timeout=2)
            self.assertEqual(denied.exception.code, 401)
            denied.exception.read()
            denied.exception.close()
        with mock.patch.object(self.server.pickup, "read_return", return_value={"matching_terminal_receipt": True}) as read:
            request = urllib.request.Request(self.base_url + "/v1/codex/return/read",
                data=json.dumps(args).encode(), headers={"Authorization": self._authorization()}, method="POST")
            with urllib.request.urlopen(request, timeout=2) as response:
                self.assertTrue(json.loads(response.read())["result"]["matching_terminal_receipt"])
            read.assert_called_once_with(source_thread_id=source, target_thread_id=THREAD_ID,
                                         workspace="fixture", completion_id=args["completion_id"])
        mismatch = {**args, "thread_id": source}
        request = urllib.request.Request(self.base_url + "/v1/codex/return/read",
            data=json.dumps(mismatch).encode(), headers={"Authorization": self._authorization()}, method="POST")
        with self.assertRaises(urllib.error.HTTPError) as denied:
            urllib.request.urlopen(request, timeout=2)
        self.assertEqual(denied.exception.code, 400)

    def _mcp_request(self, message: dict, *, authorization: str | None = None) -> urllib.request.Request:
        headers = {"Content-Type": "application/json", "Accept": "application/json"}
        if authorization is not None:
            headers["Authorization"] = authorization
        return urllib.request.Request(
            self.base_url + "/mcp",
            data=json.dumps(message).encode("utf-8"),
            headers=headers,
            method="POST",
        )

    def test_mcp_requires_bearer_and_preserves_existing_basic_route(self) -> None:
        initialize = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}
        for auth in (None, self._authorization(), "Bearer incorrect"):
            with self.assertRaises(urllib.error.HTTPError) as denied:
                urllib.request.urlopen(self._mcp_request(initialize, authorization=auth), timeout=2)
            self.assertEqual(denied.exception.code, 401)
        with urllib.request.urlopen(
            self._mcp_request(initialize, authorization=f"Bearer {self.password}"), timeout=2
        ) as response:
            payload = json.loads(response.read().decode("utf-8"))
        self.assertEqual(payload["result"]["serverInfo"]["name"], "opencode-bridge")

    def test_mcp_unavailable_rejection_closes_after_http_response(self) -> None:
        request = self._mcp_request(
            {"jsonrpc": "2.0", "id": 8, "method": "ping"},
            authorization=f"Bearer {self.password}",
        )
        with mock.patch.object(self.server, "mcp_handler", None):
            with self.assertRaises(urllib.error.HTTPError) as unavailable:
                urllib.request.urlopen(request, timeout=2)
        self.assertEqual(unavailable.exception.code, 503)
        self.assertEqual(json.loads(unavailable.exception.read()), {"error": "MCP handler is unavailable"})
        self.assertEqual(unavailable.exception.headers.get("Connection"), "close")

    def test_mcp_http_tool_schema_and_notification(self) -> None:
        auth = f"Bearer {self.password}"
        listed = {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}
        with urllib.request.urlopen(self._mcp_request(listed, authorization=auth), timeout=2) as response:
            payload = json.loads(response.read().decode("utf-8"))
        self.assertEqual(payload["result"]["tools"], bridge_module.TOOLS)
        self.assertEqual(len(payload["result"]["tools"]), 30)
        notification = {"jsonrpc": "2.0", "method": "notifications/initialized"}
        with urllib.request.urlopen(self._mcp_request(notification, authorization=auth), timeout=2) as response:
            self.assertEqual(response.status, 202)
            self.assertEqual(response.read(), b"")

    def test_mcp_http_read_only_tool_call(self) -> None:
        request = {
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "opencode_health", "arguments": {}},
        }
        with mock.patch.object(bridge_module, "ensure_server", return_value={"healthy": True, "version": "fixture"}), \
             mock.patch.object(bridge_module, "_petcrew_inbox", return_value={"latest_cursor": "fixture-cursor"}):
            with urllib.request.urlopen(
                self._mcp_request(request, authorization=f"Bearer {self.password}"), timeout=2
            ) as response:
                payload = json.loads(response.read().decode("utf-8"))
        self.assertFalse(payload["result"].get("isError", False))
        self.assertIn("fixture", json.dumps(payload["result"]))

    def test_mcp_handler_error_is_bounded_without_secret_leak(self) -> None:
        with mock.patch.object(self.server, "mcp_handler", side_effect=RuntimeError(self.password)):
            with self.assertRaises(urllib.error.HTTPError) as failure:
                urllib.request.urlopen(
                    self._mcp_request({"jsonrpc": "2.0", "id": 4, "method": "ping"},
                                      authorization=f"Bearer {self.password}"), timeout=2
                )
            self.assertEqual(failure.exception.code, 500)
            body = failure.exception.read().decode("utf-8")
            self.assertNotIn(self.password, body)

    def test_mcp_pickup_reads_through_same_reader_without_deadlock(self) -> None:
        source = "01a00000-0000-7000-8000-dc670399ebf7"
        with tempfile.TemporaryDirectory() as workspace, \
             mock.patch.object(bridge_module, "EXTERNAL_SERVER_MODE", True), \
             mock.patch.object(bridge_module, "SERVER_PASSWORD", "unrelated-native-secret"), \
             mock.patch.object(bridge_module, "_read_shared_password", return_value=self.password), \
             mock.patch.object(bridge_module, "CODEX_READER_URL", self.base_url), \
             mock.patch.object(bridge_module, "ensure_server", return_value={"healthy": True}), \
             mock.patch.object(self.server.pickup, "list_returns", return_value={"returns": []}) as pickup:
            expected_workspace = str(Path(workspace).resolve())
            request = {
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {"name": "codex_list_returns", "arguments": {
                    "source_thread_id": source, "workspace": workspace,
                }},
            }
            with urllib.request.urlopen(
                self._mcp_request(request, authorization=f"Bearer {self.password}"), timeout=3
            ) as response:
                payload = json.loads(response.read().decode("utf-8"))
        self.assertFalse(payload["result"].get("isError", False))
        self.assertEqual(payload["result"]["structuredContent"], {"returns": []})
        pickup.assert_called_once_with(source, expected_workspace)


class MikaReaderRouteTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.f = IntakeFixture(self.temp.name)
        self.password = "fixture-bearer-secret"
        self.server = server_module.create_codex_reader_server(
            self.password, bridge_module.handle_rpc, port=0, mika_intake=self.f.intake)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.base_url = f"http://127.0.0.1:{self.server.server_port}"

    tearDown = CodexReaderServerTests.tearDown
    _authorization = CodexReaderServerTests._authorization

    def post(self, payload=None, *, auth=None, raw=None):
        request = urllib.request.Request(self.base_url + "/v1/mika/card-event",
            data=raw if raw is not None else json.dumps(payload or event()).encode(),
            headers={"Authorization": auth or f"Bearer {self.password}"}, method="POST")
        try:
            with urllib.request.urlopen(request, timeout=3) as response:
                return response.status, json.loads(response.read())
        except urllib.error.HTTPError as response:
            with response:
                return response.code, json.loads(response.read())

    def test_bearer_auth_precedes_body_acceptance(self):
        for auth in ("Bearer wrong", self._authorization(), "Bearer \u00e9"):
            code, result = self.post(auth=auth)
            self.assertEqual((code, result), (401, {"error": "unauthorized"}))
        self.assertEqual(self.f.rows(), [])
        self.assertEqual(self.f.source.calls, [])

    def test_default_disabled_has_zero_callbacks_or_state_effects(self):
        self.server.mika_intake = None
        self.assertEqual(self.post(), (503, {"error": "intake_disabled"}))
        self.assertEqual(self.f.rows(), [])
        self.assertEqual(self.f.source.calls, [])

    def test_size_json_unknown_keys_and_source_rejections_are_fixed(self):
        code, result = self.post(raw=b"x" * (16 * 1024 + 1))
        self.assertEqual((code, result), (413, {"error": "request_too_large"}))
        for raw in (b"[]", b"invalid SECRET", b"{", b"\xff",
                    b'{"kind":"stage_projection","kind":"technical_activity"}',
                    b'[' * 1100 + b']' * 1100):
            self.assertEqual(self.post(raw=raw), (400, {"error": "invalid_request"}))
        code, result = self.post({**event(), "prompt": "SECRET"})
        self.assertEqual(code, 422)
        self.assertEqual(result["result"]["reason"], "unknown_keys")
        code, result = self.post(event(source_revision="rev-old"))
        self.assertEqual((code, result["result"]["reason"]), (422, "stale"))
        self.assertNotIn("SECRET", json.dumps(result))
        self.assertEqual(self.f.rows(), [])
        self.assertEqual(self.f.sink.apply_calls, [])

    def test_total_read_deadline_and_framing_rejection(self):
        with mock.patch.object(server_module, "MIKA_READ_DEADLINE_SECONDS", 0.1):
            with socket.create_connection(("127.0.0.1", self.server.server_port), timeout=2) as client:
                client.sendall(("POST /v1/mika/card-event HTTP/1.1\r\nHost: fixture\r\n"
                    f"Authorization: Bearer {self.password}\r\nContent-Length: 100\r\n\r\n{{").encode())
                response = http.client.HTTPResponse(client)
                response.begin()
                self.assertEqual(response.status, 408)
                self.assertEqual(json.loads(response.read()), {"error": "read_deadline"})
        for framing in ("Content-Length: 2\r\nContent-Length: 2", "Transfer-Encoding: chunked",
                        "Content-Length: -2", "Content-Length: bad"):
            with socket.create_connection(("127.0.0.1", self.server.server_port), timeout=2) as client:
                client.sendall(("POST /v1/mika/card-event HTTP/1.1\r\nHost: fixture\r\n"
                    f"Authorization: Bearer {self.password}\r\n{framing}\r\n\r\n{{}}").encode())
                response = http.client.HTTPResponse(client)
                response.begin()
                self.assertEqual(response.status, 400)
                self.assertEqual(json.loads(response.read()), {"error": "invalid_request"})
        self.assertEqual(self.f.rows(), [])
        self.assertEqual(self.f.source.calls, [])

    def test_durable_accept_precedes_response_and_flush_precedes_apply(self):
        original = server_module.CodexReaderHandler._send_json
        original_after = self.f.intake.after_response
        order = []
        complete = threading.Event()
        def send(handler, status, payload):
            if handler.path == "/v1/mika/card-event":
                self.assertEqual(self.f.rows()[0]["state"], "pending")
                self.assertEqual(self.f.sink.apply_calls, [])
                order.append("durable")
            original(handler, status, payload)
            if handler.path == "/v1/mika/card-event":
                order.append("response_written")
        def after(receipt):
            self.assertEqual(order, ["durable", "response_written"])
            order.append("after_response")
            original_after(receipt)
            complete.set()
        with mock.patch.object(server_module.CodexReaderHandler, "_send_json", send), \
             mock.patch.object(self.f.intake, "after_response", after):
            code, result = self.post()
            self.assertEqual(code, 202)
            self.assertEqual(result["result"]["state"], "pending")
            self.assertTrue(complete.wait(2))
        self.assertEqual(order, ["durable", "response_written", "after_response"])
        self.assertEqual(len(self.f.sink.apply_calls), 1)

    def test_lost_http_response_leaves_durable_intent_without_apply(self):
        original = server_module.CodexReaderHandler._send_json
        def send(handler, status, payload):
            if handler.path == "/v1/mika/card-event" and status == 202:
                raise BrokenPipeError("SECRET")
            original(handler, status, payload)
        with mock.patch.object(server_module.CodexReaderHandler, "_send_json", send):
            with self.assertRaises(http.client.RemoteDisconnected):
                self.post()
        self.assertEqual(self.f.rows()[0]["state"], "pending")
        self.assertEqual(self.f.sink.apply_calls, [])
        report = self.f.engine.deliver_batch("reconnect", limit=1)
        self.assertEqual(report["applied"], 1)

    def test_duplicate_after_delivered_intent_has_zero_second_apply(self):
        complete = threading.Event()
        original = self.f.intake.after_response
        def after(receipt):
            original(receipt)
            complete.set()
        with mock.patch.object(self.f.intake, "after_response", after):
            self.assertEqual(self.post()[0], 202)
            self.assertTrue(complete.wait(2))
        code, body = self.post()
        self.assertEqual((code, body["result"]["status"], body["result"]["state"]),
                         (200, "duplicate", "acked"))
        self.assertEqual(len(self.f.sink.apply_calls), 1)

    def test_slow_admitted_sink_keeps_reader_and_mcp_independent(self):
        entered, release, completed = threading.Event(), threading.Event(), threading.Event()
        original = self.f.intake.after_response
        def slow_apply():
            entered.set()
            self.assertTrue(release.wait(2))
        def after(receipt):
            try:
                original(receipt)
            finally:
                completed.set()
        self.f.sink.on_apply = slow_apply
        with mock.patch.object(self.f.intake, "after_response", after):
            try:
                self.assertEqual(self.post()[0], 202)
                self.assertTrue(entered.wait(1))
                request = urllib.request.Request(self.base_url + "/v1/codex/anchor",
                    data=json.dumps({"thread_id": THREAD_ID}).encode(),
                    headers={"Authorization": self._authorization()}, method="POST")
                with mock.patch.object(server_module, "capture_thread_anchor", return_value={"fixture": True}):
                    with urllib.request.urlopen(request, timeout=1) as response:
                        self.assertTrue(json.loads(response.read())["result"]["fixture"])
                request = urllib.request.Request(self.base_url + "/mcp",
                    data=json.dumps({"jsonrpc": "2.0", "id": 9, "method": "ping"}).encode(),
                    headers={"Authorization": f"Bearer {self.password}"}, method="POST")
                with urllib.request.urlopen(request, timeout=1) as response:
                    self.assertEqual(json.loads(response.read())["id"], 9)
            finally:
                release.set()
                self.assertTrue(completed.wait(2))
        self.assertEqual(len(self.f.sink.apply_calls), 1)


if __name__ == "__main__":
    unittest.main()
