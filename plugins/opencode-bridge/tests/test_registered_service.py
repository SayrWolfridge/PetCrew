import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch, Mock

import os
sys.path.insert(0, str(Path(__file__).parents[1] / 'scripts'))
import opencode_launch as launch
import opencode_external_server as server


class RegisteredServiceTests(unittest.TestCase):
    def record(self, root, **overrides):
        path = root / 'opencode/service.json'
        path.parent.mkdir(parents=True, exist_ok=True)
        record = dict(pid=1234, url='http://127.0.0.1:18483', version='2.4.3', password='fixture-only')
        record.update(overrides)
        path.write_text(json.dumps(record), encoding='utf-8')
        return path

    def test_existing_dynamic_service_is_read_only_and_credentials_bound(self):
        with tempfile.TemporaryDirectory() as temp:
            path = self.record(Path(temp))
            before = path.read_bytes()
            with patch.object(launch.RegisteredProcess, 'poll', return_value=None):
                url, process, registration, port = launch.registered_service_connection({'XDG_STATE_HOME': temp})
                self.assertEqual((url, process.pid, port), ('http://127.0.0.1:18483', 1234, '18483'))
                self.assertFalse(hasattr(process, 'terminate'))
                self.assertEqual(launch.registered_child_password(registration, process, port), 'fixture-only')
                self.assertEqual(path.read_bytes(), before)
                self.record(Path(temp), pid=5678)
                with self.assertRaises(RuntimeError):
                    launch.registered_child_password(registration, process, port)
            self.assertNotEqual(path.read_bytes(), before)  # Only the explicit fixture edit.

    def test_invalid_existing_service_never_becomes_missing_fallback(self):
        cases = [{'url': 'https://127.0.0.1:18483'}, {'url': 'http://example.org:18483'},
                 {'url': 'http://user:pass@127.0.0.1:18483'}, {'url': 'http://127.0.0.1:18483/a'},
                 {'url': 'http://127.0.0.1:18483?x=1'}, {'url': 'http://127.0.0.1:99999'},
                 {'pid': True}, {'pid': -1}, {'password': ''}, {'version': '1.2.0'}]
        with tempfile.TemporaryDirectory() as temp, patch.object(launch.RegisteredProcess, 'poll', return_value=None):
            for case in cases:
                with self.subTest(case=case):
                    path = self.record(Path(temp), **case)
                    before = path.read_bytes()
                    with self.assertRaises(RuntimeError):
                        launch.registered_service_connection({'XDG_STATE_HOME': temp})
                    self.assertEqual(path.read_bytes(), before)

    def test_dead_or_corrupt_registration_fails_closed(self):
        with tempfile.TemporaryDirectory() as temp:
            path = self.record(Path(temp))
            with patch.object(launch.RegisteredProcess, 'poll', return_value=0), self.assertRaises(RuntimeError):
                launch.registered_service_connection({'XDG_STATE_HOME': temp})
            for raw in ('{', '[]', 'x' * 8193):
                path.write_text(raw)
                with self.assertRaises(RuntimeError):
                    launch.registered_service_connection({'XDG_STATE_HOME': temp})

    def test_only_absent_record_allows_original_owned_child_flow(self):
        with tempfile.TemporaryDirectory() as temp:
            self.assertIsNone(launch.registered_service_connection({'XDG_STATE_HOME': temp}))

    @patch.dict(os.environ, {})
    def test_attached_bridge_never_spawns_or_terminates_service(self):
        attached = SimpleNamespace(pid=1234, poll=Mock(side_effect=[None, 0]))
        bridge = SimpleNamespace(ensure_server=Mock(return_value={'healthy': True}), handle_rpc=Mock())
        reader = Mock()
        with patch.dict(sys.modules, {'opencode_bridge': bridge}), \
             patch.object(server, '_read_shared_password', return_value='fixture-only'), \
             patch.object(server, 'registered_service_connection', return_value=('http://127.0.0.1:18483', attached, Path('/fixture'), '18483')), \
             patch.object(server, 'create_runtime_reader', return_value=reader), \
             patch.object(server, 'create_native_anchor_reader', return_value=None), \
             patch.object(server.threading, 'Thread', return_value=Mock()), \
             patch.object(server, 'configure_launch') as configure, \
             patch.object(server.subprocess, 'Popen') as spawn, \
             patch.object(server.subprocess, 'run') as run:
            self.assertEqual(server.main(), 1)
        configure.assert_not_called()
        spawn.assert_not_called()
        run.assert_not_called()
        bridge.ensure_server.assert_called_once()
        reader.shutdown.assert_called_once()
        reader.server_close.assert_called_once()

    @patch.dict(os.environ, {})
    def test_unhealthy_registration_never_falls_back_to_launch(self):
        bridge = SimpleNamespace(ensure_server=Mock(side_effect=RuntimeError("unavailable")))
        with patch.dict(sys.modules, {"opencode_bridge": bridge}), \
             patch.object(server, "_read_shared_password", return_value="fixture-only"), \
             patch.object(server, "registered_service_connection", return_value=(
                 "http://127.0.0.1:18483", Mock(), Path("fixture"), "18483")), \
             patch.object(server, "configure_launch") as configure, \
             patch.object(server, "create_runtime_reader") as reader, \
             patch.object(server.subprocess, "Popen") as spawn:
            with self.assertRaisesRegex(RuntimeError, "unavailable"):
                server.main()
        configure.assert_not_called()
        reader.assert_not_called()
        spawn.assert_not_called()
