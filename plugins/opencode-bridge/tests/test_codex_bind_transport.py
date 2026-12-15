from __future__ import annotations

import json
from pathlib import Path
import tempfile
import threading
import unittest
from unittest import mock
import urllib.error
import urllib.request

from test_codex_reader_server import THREAD_ID, server_module
import opencode_bridge as bridge
import codex_relay

SOURCE = "01a00000-0000-7000-8000-dc670399ebf7"
ARGS = {"target_thread_id": THREAD_ID, "source_thread_id": SOURCE,
        "target_cursor": "00000000-0000-4000-8000-000000000099:27"}
ANCHOR = {"turn_id": None, "item_hashes": {}}


def rpc(name, args):
    return {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args}}


class BindTransportTests(unittest.TestCase):
    def setUp(self):
        self.password = "fixture-only"
        server = server_module.create_codex_reader_server(self.password, bridge.handle_rpc, port=0)
        worker = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        worker.start()
        self.addCleanup(server.server_close)
        self.addCleanup(worker.join, 2)
        self.addCleanup(server.shutdown)
        self.base_url = f"http://127.0.0.1:{server.server_port}"

    def request(self, name, args, authorized=True):
        headers = {"Content-Type": "application/json"}
        if authorized:
            headers["Authorization"] = f"Bearer {self.password}"
        request = urllib.request.Request(self.base_url + "/mcp",
            headers=headers, data=json.dumps(rpc(name, args)).encode())
        with urllib.request.urlopen(request, timeout=3) as response:
            return json.load(response)["result"]

    def test_authenticated_mcp_bind_reconciles_exact_state_and_rolls_back(self):
        with tempfile.TemporaryDirectory() as folder, mock.patch.object(
            codex_relay, "relay_dir", return_value=Path(folder)
        ), mock.patch.object(bridge, "_codex_bind_completion_cursor", return_value=41) as core, mock.patch.object(
            bridge, "CODEX_READER_URL", self.base_url
        ), mock.patch.object(bridge, "_read_shared_password", return_value=self.password), mock.patch.object(
            server_module, "capture_thread_anchor", return_value=ANCHOR,
        ) as anchor:
            args = dict(ARGS, workspace=folder)
            with self.assertRaises(urllib.error.HTTPError) as denied:
                self.request("codex_bind_return", args, authorized=False)
            self.assertEqual(denied.exception.code, 401)
            core.assert_not_called()
            self.assertIsNone(codex_relay.binding_status(THREAD_ID))
            prepared = self.request("codex_bind_return", args)["structuredContent"]
            self.assertEqual(prepared["return_state"], "prepared")
            self.assertFalse(prepared["return_armed"])
            self.assertEqual(prepared["baseline_completion_cursor"], 41)
            self.assertEqual(codex_relay.binding_status(THREAD_ID)["binding_id"], prepared["binding_id"])
            anchor.assert_called_once_with(THREAD_ID)
            result = self.request("codex_rollback_return", dict(
                target_thread_id=THREAD_ID, workspace=folder,
                binding_id=prepared["binding_id"], rollback_token=prepared["rollback_token"]))
            self.assertTrue(result["structuredContent"]["rolled_back"])
            self.assertIsNone(codex_relay.binding_status(THREAD_ID))

    def test_anchor_failure_does_not_bind_or_expose_detail(self):
        with tempfile.TemporaryDirectory() as folder, mock.patch.object(
            bridge, "_codex_bind_completion_cursor", return_value=41
        ), mock.patch.object(bridge, "capture_thread_anchor", side_effect=TimeoutError("private detail")), mock.patch.object(
            bridge, "register_codex_binding"
        ) as bind:
            result = self.request("codex_bind_return", dict(ARGS, workspace=folder))
            self.assertTrue(result["isError"])
            self.assertIn("reader_target_anchor", result["structuredContent"]["error"])
            self.assertNotIn("private detail", result["structuredContent"]["error"])
            bind.assert_not_called()
