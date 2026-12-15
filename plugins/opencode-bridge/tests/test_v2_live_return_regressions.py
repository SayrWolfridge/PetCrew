"""Production-shaped contracts exposed by the installed 2.3.2 canary."""
import base64
import io
from pathlib import Path
import sys
import unittest
from unittest import mock
from urllib.parse import parse_qs, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
import opencode_bridge as bridge
from opencode_v2_http import V2Transport


class V2LiveReturnRegressionTests(unittest.TestCase):
    def test_reader_uses_shared_credential_without_native_health(self):
        response = io.BytesIO(b'{"result":{"returns":[]}}')
        with mock.patch.object(bridge, 'SERVER_PASSWORD', 'native-v2-fixture'), \
             mock.patch.object(bridge, '_read_shared_password', return_value='shared-reader-fixture'), \
             mock.patch.object(bridge, 'ensure_server', side_effect=AssertionError('native health')), \
             mock.patch.object(bridge.urllib.request, 'urlopen', return_value=response) as open_url:
            self.assertEqual(bridge._codex_reader_request('/v1/relay/returns/list', {}), {'returns': []})
            request = open_url.call_args.args[0]
            expected = base64.b64encode(b'opencode:shared-reader-fixture').decode()
            self.assertEqual(request.get_header('Authorization'), 'Basic ' + expected)

    def test_missing_shared_credential_fails_before_network(self):
        with mock.patch.object(bridge, '_read_shared_password', return_value=None), \
             mock.patch.object(bridge.urllib.request, 'urlopen') as open_url:
            with self.assertRaisesRegex(RuntimeError, 'not configured for the Codex return reader'):
                bridge._codex_reader_request('/v1/relay/returns/list', {})
            open_url.assert_not_called()

    def test_native_cursor_replaces_order_for_inventory_and_both_history_windows(self):
        for route, direction, limit in (
            ('/session', 'asc', '100'),
            ('/session/ses_canary/message', 'asc', None),
            ('/session/ses_canary/message?limit=20', 'desc', '20'),
        ):
            with self.subTest(route=route):
                seen = []

                def reject_invalid_native_query(method, path, **_kwargs):
                    query = parse_qs(urlsplit(path).query)
                    self.assertFalse('cursor' in query and 'order' in query)
                    seen.append(query)
                    cursor = 'vendor-generated-direction-cursor' if len(seen) == 1 else None
                    return {'data': [], 'cursor': {'next': cursor}}

                V2Transport(reject_invalid_native_query).request('GET', route, workspace=str(Path.cwd()))
                self.assertEqual(len(seen), 2)
                self.assertEqual(seen[0]['order'], [direction])
                self.assertEqual(seen[1]['cursor'], ['vendor-generated-direction-cursor'])
                if limit is not None:
                    self.assertEqual(seen[0]['limit'], [limit])
                    self.assertEqual(seen[1]['limit'], [limit])
                if route == '/session':
                    self.assertEqual(seen[0]['directory'], seen[1]['directory'])
