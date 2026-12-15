from __future__ import annotations

import importlib.util
import json
import sys
import unittest
from pathlib import Path
from unittest import mock


SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
SPEC = importlib.util.spec_from_file_location(
    "opencode_external_server_test",
    SCRIPTS / "opencode_external_server.py",
)
assert SPEC and SPEC.loader
server_module = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = server_module
SPEC.loader.exec_module(server_module)


class OpenCodeExternalServerTests(unittest.TestCase):
    def test_explicit_secret_required_before_start(self):
        with mock.patch.dict(server_module.os.environ, {}, clear=True), \
                mock.patch.object(server_module.os, "name", "posix"), \
                mock.patch.object(server_module.subprocess, "Popen") as start:
            with self.assertRaisesRegex(RuntimeError, "OPENCODE_BRIDGE_PASSWORD"):
                server_module.main()
            start.assert_not_called()

    def test_loopback_service_and_headless_config(self):
        self.assertEqual(server_module.SERVER_HOST, "127.0.0.1")
        self.assertEqual(server_module.SERVER_PORT, "4098")
        config = json.loads(server_module._bridge_inline_config('{"mcp":{"other":{"enabled":true}}}'))
        self.assertFalse(config["mcp"]["playwright"]["enabled"])
        self.assertTrue(config["mcp"]["other"]["enabled"])
        with self.assertRaises(RuntimeError):
            server_module._bridge_inline_config("[]")

    def test_auth_is_separate_and_invalid_health_fails_closed(self):
        import opencode_bridge as bridge
        with mock.patch.object(bridge, "EXTERNAL_NATIVE_PASSWORD", lambda: "native"), \
                mock.patch.object(bridge, "_health", return_value={"healthy": True, "api_major": 2}) as probe:
            self.assertTrue(server_module._opencode_server_healthy("reader"))
            probe.assert_called_once_with("native", timeout=0.8)
            probe.return_value = {"healthy": True}
            self.assertFalse(server_module._opencode_server_healthy("reader"))
            probe.side_effect = TimeoutError()
            self.assertFalse(server_module._opencode_server_healthy("reader"))
