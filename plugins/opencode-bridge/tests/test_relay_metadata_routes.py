from __future__ import annotations

import base64
import http.client
import json
import os
import socket
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path
from unittest import mock


SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
import return_journal as journal_module
from source_pickup import SourcePickup
import codex_reader_server as reader


SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
GENERATION = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
PASSWORD = "fixture-reader-password"


class Providers:
    def validate(self, _record):
        return True


class RecordingPickup:
    def __init__(self):
        self.calls = []

    def list_returns(self, source):
        self.calls.append(("list_returns", source))
        return {"source_thread_id": source, "returns": []}

    def consume_notice(self, source, notice):
        self.calls.append(("consume_notice", source, notice))
        return {"notice_id": notice, "consumed": True}

    def open_manual_pickup(self, source):
        self.calls.append(("open_manual_pickup", source))
        return None

    def resolve_notice(self, source, notice, token):
        self.calls.append(("resolve_notice", source, notice, token))
        return {"resolved": False, "reason": "stale_resolution"}


class RelayMetadataRouteTests(unittest.TestCase):
    def setUp(self):
        self.password = PASSWORD
        self.adapter = RecordingPickup()
        self.server = reader.create_codex_reader_server(
            self.password, port=0, source_pickup=self.adapter
        )
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.base = f"http://127.0.0.1:{self.server.server_port}"

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)

    def _post(self, path, payload, *, auth=True, raw=None):
        data = raw if raw is not None else json.dumps(payload).encode("utf-8")
        headers = {"Content-Type": "application/json"}
        if auth:
            value = base64.b64encode(f"opencode:{self.password}".encode()).decode()
            headers["Authorization"] = auth if isinstance(auth, str) else f"Basic {value}"
        request = urllib.request.Request(self.base + path, data=data, headers=headers, method="POST")
        try:
            with urllib.request.urlopen(request, timeout=2) as response:
                return response.status, json.loads(response.read().decode("utf-8"))
        except urllib.error.HTTPError as error:
            return error.code, json.loads(error.read().decode("utf-8"))

    def _authorization(self):
        value = base64.b64encode(f"opencode:{self.password}".encode()).decode()
        return f"Basic {value}"

    def test_four_routes_keep_exact_source_identity_and_dispatch(self):
        cases = [
            ("/v1/relay/returns/list", {"source_thread_id": SOURCE}, "list_returns"),
            ("/v1/relay/notice/consume", {"source_thread_id": SOURCE, "notice_id": "notice-x"}, "consume_notice"),
            ("/v1/relay/notice/manual", {"source_thread_id": SOURCE}, "open_manual_pickup"),
            ("/v1/relay/notice/resolve", {"source_thread_id": SOURCE, "notice_id": "notice-x", "resolution_token": "a" * 64}, "resolve_notice"),
        ]
        for path, body, _ in cases:
            status, result = self._post(path, body)
            self.assertEqual(status, 200)
            self.assertIn("result", result)
        self.assertEqual([call[0] for call in self.adapter.calls], [case[2] for case in cases])
        self.assertTrue(all(call[1] == SOURCE for call in self.adapter.calls))

    def test_auth_schema_and_unavailable_capability_precede_adapter_mutation(self):
        valid = {"source_thread_id": SOURCE, "notice_id": "notice-x"}
        status, body = self._post("/v1/relay/notice/consume", valid, auth=False)
        self.assertEqual((status, body["error"]), (401, "unauthorized"))
        status, body = self._post(
            "/v1/relay/notice/consume", valid, auth="Basic wrong-credential"
        )
        self.assertEqual((status, body["error"]), (401, "unauthorized"))
        for payload in (
            {"source_thread_id": SOURCE.upper(), "notice_id": "notice-x"},
            {"source_thread_id": "bad", "notice_id": "notice-x"},
            {**valid, "workspace": "C:/private"},
            {"source_thread_id": SOURCE, "notice_id": "notice-x", "resolution_token": "a" * 64},
        ):
            status, _ = self._post("/v1/relay/notice/consume", payload)
            self.assertEqual(status, 400)
        duplicated = json.dumps({"source_thread_id": SOURCE, "notice_id": "first"}).replace(
            '"notice_id": "first"', '"notice_id": "first", "notice_id": "second"'
        )
        status, _ = self._post(
            "/v1/relay/notice/consume", {}, raw=duplicated.encode("utf-8")
        )
        self.assertEqual(status, 400)
        self.assertEqual(self.adapter.calls, [])

    def test_oversized_and_incomplete_requests_are_rejected_before_mutation(self):
        oversized = json.dumps({"source_thread_id": SOURCE}).encode() + b" " * (1024 * 1024)
        status, _ = self._post("/v1/relay/returns/list", {}, raw=oversized)
        self.assertEqual(status, 400)

        connection = http.client.HTTPConnection("127.0.0.1", self.server.server_port, timeout=2)
        connection.putrequest("POST", "/v1/relay/returns/list")
        connection.putheader("Authorization", self._authorization())
        connection.putheader("Content-Type", "application/json")
        connection.putheader("Content-Length", "40")
        connection.endheaders()
        connection.send(b'{"source_thread_id":')
        connection.sock.shutdown(socket.SHUT_WR)
        response = connection.getresponse()
        self.assertEqual(response.status, 400)
        response.read()
        connection.close()
        self.assertEqual(self.adapter.calls, [])

    def test_oversized_post_returns_http_error_before_graceful_close(self):
        body = json.dumps({"source_thread_id": SOURCE}).encode() + b" " * (1024 * 1024)
        connection = http.client.HTTPConnection("127.0.0.1", self.server.server_port, timeout=2)
        connection.request(
            "POST", "/v1/relay/returns/list", body=body,
            headers={"Authorization": self._authorization(), "Content-Type": "application/json"},
        )
        response = connection.getresponse()
        self.assertEqual(response.status, 400)
        self.assertEqual(json.loads(response.read().decode("utf-8")), {"error": "invalid request size"})
        self.assertEqual(response.getheader("Connection"), "close")
        self.assertEqual(self.adapter.calls, [])
        connection.close()

    def test_unauthorized_post_body_returns_401_before_graceful_close(self):
        body = json.dumps({"source_thread_id": SOURCE}).encode("utf-8")
        connection = http.client.HTTPConnection("127.0.0.1", self.server.server_port, timeout=2)
        connection.request(
            "POST", "/v1/relay/returns/list", body=body,
            headers={"Content-Type": "application/json"},
        )
        response = connection.getresponse()
        self.assertEqual(response.status, 401)
        self.assertEqual(json.loads(response.read().decode("utf-8")), {"error": "unauthorized"})
        self.assertEqual(response.getheader("Connection"), "close")
        self.assertEqual(self.adapter.calls, [])
        connection.close()

    def test_rejected_post_framing_returns_without_waiting_for_declared_upload(self):
        for content_length in ("999999999999999999", "not-a-number"):
            with self.subTest(content_length=content_length):
                client = socket.create_connection(("127.0.0.1", self.server.server_port), timeout=2)
                client.settimeout(2)
                client.sendall((
                    "POST /v1/relay/returns/list HTTP/1.1\r\n"
                    f"Host: 127.0.0.1:{self.server.server_port}\r\n"
                    f"Authorization: {self._authorization()}\r\n"
                    "Content-Type: application/json\r\n"
                    f"Content-Length: {content_length}\r\n"
                    "Connection: close\r\n\r\n"
                ).encode("ascii"))
                started = time.monotonic()
                response = http.client.HTTPResponse(client)
                response.begin()
                body = response.read()
                elapsed = time.monotonic() - started
                self.assertEqual(response.status, 400)
                self.assertEqual(response.getheader("Connection"), "close")
                self.assertEqual(json.loads(body.decode("utf-8")), {"error": "invalid request size"} if content_length.isdigit() else {"error": "invalid Content-Length"})
                self.assertLess(elapsed, 0.5)
                client.close()
        self.assertEqual(self.adapter.calls, [])

    def test_mcp_bearer_auth_exposes_source_only_tool_call(self):
        import opencode_bridge as bridge

        self.server.mcp_handler = bridge.handle_rpc
        request = urllib.request.Request(
            self.base + "/mcp",
            data=json.dumps({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {"name": "relay_list_returns", "arguments": {"source_thread_id": SOURCE}},
            }).encode("utf-8"),
            headers={"Authorization": f"Bearer {self.password}", "Content-Type": "application/json"},
            method="POST",
        )
        with mock.patch.object(bridge, "EXTERNAL_SERVER_MODE", True), \
             mock.patch.object(bridge, "_codex_reader_request", return_value={"source_thread_id": SOURCE}):
            with urllib.request.urlopen(request, timeout=2) as response:
                payload = json.loads(response.read().decode("utf-8"))
        self.assertEqual(payload["id"], 7)
        self.assertFalse(payload["result"]["isError"])

        denied = urllib.request.Request(
            self.base + "/mcp", data=b"{}", headers={"Content-Type": "application/json"}, method="POST"
        )
        with self.assertRaises(urllib.error.HTTPError) as error:
            urllib.request.urlopen(denied, timeout=2)
        self.assertEqual(error.exception.code, 401)

        disabled = reader.create_codex_reader_server(PASSWORD, port=0)
        thread = threading.Thread(target=disabled.serve_forever, daemon=True)
        thread.start()
        try:
            self.base = f"http://127.0.0.1:{disabled.server_port}"
            status, body = self._post("/v1/relay/returns/list", {"source_thread_id": SOURCE})
            self.assertEqual((status, body["error"]), (503, "source_pickup_unavailable"))
        finally:
            disabled.shutdown()
            disabled.server_close()
            thread.join(timeout=2)
            self.base = f"http://127.0.0.1:{self.server.server_port}"

    def test_real_pickup_runs_through_owned_ephemeral_reader(self):
        with tempfile.TemporaryDirectory() as root, mock.patch.dict(os.environ, {"LOCALAPPDATA": root}):
            journal = journal_module.ReturnJournal()
            record = journal.intake(
                "codex", SOURCE, "completion:" + "1" * 64, GENERATION,
                cursor=1, terminal_phase="completed", workspace=r"C:\fixture\workspace",
                session_id="session-fixture", codex_thread_id=SOURCE,
            )
            journal.transition(record.job_id, journal_module.WAITING)
            journal.transition(record.job_id, journal_module.FINISHED, terminal_evidence="fixture")
            journal.mark_bookkeeping(record.job_id, claimed=True, closed=True)
            journal.update_source_wake(
                SOURCE, "intake_receipt", {
                    "provider": record.provider, "completion_id": record.completion_id,
                    "binding_generation": record.binding_generation, "job_id": record.job_id,
                    "workspace": record.workspace, "session": record.session_id,
                }, create=True,
            )
            pickup = SourcePickup(PASSWORD, journal=journal, providers=Providers())
            live = reader.create_codex_reader_server(PASSWORD, port=0, source_pickup=pickup)
            worker = threading.Thread(target=live.serve_forever, daemon=True)
            worker.start()
            base_before = self.base
            self.base = f"http://127.0.0.1:{live.server_port}"
            try:
                status, listing = self._post("/v1/relay/returns/list", {"source_thread_id": SOURCE})
                self.assertEqual(status, 200)
                self.assertEqual(listing["result"]["returns"][0]["job_id"], record.job_id)
                status, manual = self._post("/v1/relay/notice/manual", {"source_thread_id": SOURCE})
                self.assertEqual(status, 200)
                self.assertEqual(manual["result"]["count"], 1)
                notice = manual["result"]["notice_id"]
                status, consumed = self._post("/v1/relay/notice/consume", {"source_thread_id": SOURCE, "notice_id": notice})
                self.assertEqual(status, 200)
                self.assertTrue(consumed["result"]["consumed"])
                latest = pickup.list_returns(SOURCE)
                status, resolved = self._post("/v1/relay/notice/resolve", {
                    "source_thread_id": SOURCE, "notice_id": notice,
                    "resolution_token": latest["resolution_token"],
                })
                self.assertEqual(status, 200)
                self.assertTrue(resolved["result"]["resolved"])
            finally:
                live.shutdown()
                live.server_close()
                worker.join(timeout=2)
                self.base = base_before


if __name__ == "__main__":
    unittest.main()
