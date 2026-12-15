from __future__ import annotations

import sys
import unittest
from pathlib import Path
from unittest import mock


SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
import opencode_bridge as bridge


SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
NOTICE = "notice-fixture"
TOKEN = "a" * 64


class RelayMetadataMcpTests(unittest.TestCase):
    def test_all_four_source_tools_dispatch_before_workspace_validation(self):
        cases = [
            ("relay_list_returns", {"source_thread_id": SOURCE}, "/v1/relay/returns/list"),
            ("relay_consume_notice", {"source_thread_id": SOURCE, "notice_id": NOTICE}, "/v1/relay/notice/consume"),
            ("relay_open_manual_pickup", {"source_thread_id": SOURCE}, "/v1/relay/notice/manual"),
            ("relay_resolve_notice", {"source_thread_id": SOURCE, "notice_id": NOTICE, "resolution_token": TOKEN}, "/v1/relay/notice/resolve"),
        ]
        with mock.patch.object(bridge, "EXTERNAL_SERVER_MODE", True), \
             mock.patch.object(bridge, "_validate_workspace", side_effect=AssertionError("workspace lookup")), \
             mock.patch.object(bridge, "_codex_reader_request", return_value={"source_thread_id": SOURCE}) as request:
            for name, args, path in cases:
                response = bridge.call_tool(name, args)
                self.assertEqual(response["structuredContent"], {"source_thread_id": SOURCE})
                self.assertEqual(request.call_args.args[0], path)
                self.assertEqual(request.call_args.args[1], args)
        self.assertEqual(request.call_count, 4)

    def test_closed_schemas_exact_validation_and_default_capability(self):
        names = {
            "relay_list_returns": {"source_thread_id"},
            "relay_consume_notice": {"source_thread_id", "notice_id"},
            "relay_open_manual_pickup": {"source_thread_id"},
            "relay_resolve_notice": {"source_thread_id", "notice_id", "resolution_token"},
        }
        by_name = {tool["name"]: tool for tool in bridge.TOOLS}
        for name, required in names.items():
            schema = by_name[name]["inputSchema"]
            self.assertFalse(schema["additionalProperties"])
            self.assertEqual(set(schema["required"]), required)
            self.assertNotIn("workspace", schema["properties"])
        self.assertIn("observation", by_name["relay_list_returns"]["description"])

        with mock.patch.object(bridge, "EXTERNAL_SERVER_MODE", False), \
             mock.patch.object(bridge, "_codex_reader_request") as request:
            with self.assertRaisesRegex(RuntimeError, "existing configured external Bridge reader"):
                bridge.call_tool("relay_list_returns", {"source_thread_id": SOURCE})
            request.assert_not_called()

        invalid = [
            ("relay_list_returns", {"source_thread_id": SOURCE, "workspace": "C:/private"}),
            ("relay_list_returns", {"source_thread_id": SOURCE.upper()}),
            ("relay_consume_notice", {"source_thread_id": SOURCE, "notice_id": "bad\nnotice"}),
            ("relay_resolve_notice", {"source_thread_id": SOURCE, "notice_id": NOTICE, "resolution_token": "A" * 64}),
        ]
        with mock.patch.object(bridge, "EXTERNAL_SERVER_MODE", True), \
             mock.patch.object(bridge, "_codex_reader_request") as request:
            for name, args in invalid:
                with self.assertRaises(ValueError):
                    bridge.call_tool(name, args)
            request.assert_not_called()


if __name__ == "__main__":
    unittest.main()
