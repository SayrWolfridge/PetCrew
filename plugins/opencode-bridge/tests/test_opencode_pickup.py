from __future__ import annotations

from datetime import datetime, timezone
import hashlib
import importlib
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))
import codex_reader_server
import opencode_bridge
import opencode_pickup
import relay_providers
import return_journal
from source_wake import SourceWakeState

SOURCE = "01a00000-0000-7000-8000-dc670399ebf7"
OTHER = "01a00000-0000-7000-8000-6fa30b6bc173"
COMPLETION = "completion:" + "a" * 64


class OpenCodePickupTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.env = mock.patch.dict(os.environ, {"LOCALAPPDATA": self.tmp.name})
        self.env.start()
        self.addCleanup(self.env.stop)
        self.journal_module = importlib.reload(return_journal)
        self.journal = self.journal_module.ReturnJournal()
        self.providers = importlib.reload(relay_providers)
        self.opencode = importlib.import_module("opencode_relay")
        self.cursor = mock.patch.object(self.opencode, "_read_cursor", return_value=0)
        self.cursor.start()
        self.addCleanup(self.cursor.stop)
        self.session = "ses_pickup_exact"
        self.binding = self.opencode.register_binding(self.session, self.tmp.name, SOURCE)[0]
        self.event = dict(
            provider="opencode", cursor=1,
            session_id=self.binding["opaque_session_id"],
            completion_id=COMPLETION, phase="completed",
            agent_id="turn:" + "b" * 64,
            completed_at=datetime.now(timezone.utc).isoformat(),
        )
        fields = self.providers.lookup_event(self.event)
        self.assertIsNotNone(fields)
        self.record = self.journal.intake(**fields)
        self.journal.transition(self.record.job_id, self.journal_module.WAITING)
        self.assertTrue(self.providers.claim(self.record))
        self.journal.mark_bookkeeping(self.record.job_id, claimed=True)
        self.journal.transition(self.record.job_id, self.journal_module.FINISHED,
                                terminal_evidence="monitor_pickup_ready")
        self.journal.mark_bookkeeping(self.record.job_id, closed=True)
        self.dispatcher = self.journal_module.ReturnDispatcher(
            self.journal, providers=self.providers, publisher=lambda _event: (202, "")
        )
        self.message = {"id": "msg_exact", "role": "assistant", "text": "Exact answer"}
        self.reader = mock.Mock(return_value={"assistant_message": self.message.copy()})
        self.pickup = opencode_pickup.OpenCodePickup(
            "reader-secret", dispatcher=self.dispatcher, reader=self.reader
        )
        self.args = dict(source_thread_id=SOURCE, workspace=self.tmp.name,
                         session_id=self.session, completion_id=COMPLETION)

    def test_old_completion_is_found_in_full_240_message_history(self):
        raw_session = "ses_history240"
        completion = opencode_bridge._terminal_completion_id(raw_session, "message-7", "completed")
        history = [{"info": {"id": f"message-{index}", "role": "assistant",
                              "sessionID": raw_session, "time": {"completed": index}},
                    "parts": [{"type": "text", "text": f"answer-{index}"}]}
                   for index in range(240)]
        with mock.patch.object(opencode_bridge, "_workspace_sessions",
                               return_value=[{"id": raw_session, "directory": self.tmp.name}]), \
             mock.patch.object(opencode_bridge, "_request",
                 side_effect=[history[-100:], history]) as request:
            result = opencode_bridge.read_exact_completion(
                self.tmp.name, raw_session, completion
            )
        self.assertEqual(request.call_count, 2)
        self.assertEqual(result["assistant_message"]["id"], "message-7")
        self.assertEqual(result["assistant_message"]["text"], "answer-7")
        self.assertEqual(request.call_args_list[-1].kwargs["max_bytes"], 8 * 1024 * 1024)

    def test_exact_read_accept_and_duplicate_preserve_provider_delivery(self):
        receipt = self.pickup.read_return(**self.args)
        self.assertEqual(receipt["assistant_message"]["text"], "Exact answer")
        self.assertEqual(self.record.lifecycle, "finished")
        result = self.pickup.accept_return(**self.args,
                                           acceptance_token=receipt["acceptance_token"])
        self.assertTrue(result["accepted"])
        self.assertTrue(self.record.bookkeeping_closed)
        self.assertIn(COMPLETION, self.opencode._read_binding(self.record.session_id)["delivered_completion_ids"])
        sequence = self.record.sequence
        duplicate = self.pickup.accept_return(**self.args,
                                              acceptance_token=receipt["acceptance_token"])
        self.assertTrue(duplicate["already_accepted"])
        self.assertEqual(self.record.sequence, sequence)

    def test_wake_backed_read_needs_consumed_and_observed_notice(self):
        source = self.journal._get_journal(self.record.source_key)
        wake = SourceWakeState.create(SOURCE)
        wake.intake_receipt(SOURCE, dict(
            provider="opencode", completion_id=COMPLETION,
            binding_generation=self.record.binding_generation,
            job_id=self.record.job_id, workspace=self.tmp.name,
            session=self.record.session_id,
        ))
        plan = wake.prepare_notice(SOURCE)
        wake.consume_notice(SOURCE, plan["notice_id"])
        source.source_wake = wake
        source._persist()
        self.assertIsNone(self.pickup.read_return(**self.args)["acceptance_token"])
        wake.list_pending(SOURCE)
        source._persist()
        self.assertIsNotNone(self.pickup.read_return(**self.args)["acceptance_token"])

    def test_token_rejects_message_change_foreign_source_and_binding_generation(self):
        receipt = self.pickup.read_return(**self.args)
        self.reader.return_value = {"assistant_message": {**self.message, "text": "changed"}}
        with self.assertRaisesRegex(RuntimeError, "stale"):
            self.pickup.accept_return(**self.args,
                                      acceptance_token=receipt["acceptance_token"])
        with self.assertRaises(RuntimeError):
            self.pickup.read_return(**{**self.args, "source_thread_id": OTHER})
        with tempfile.TemporaryDirectory() as other_workspace:
            with self.assertRaises(RuntimeError):
                self.pickup.read_return(**{**self.args, "workspace": other_workspace})
        with self.assertRaises(RuntimeError):
            self.pickup.read_return(**{**self.args, "session_id": "ses_foreign"})
        self.reader.return_value = {"assistant_message": self.message.copy()}
        receipt = self.pickup.read_return(**self.args)
        self.opencode.register_binding(self.session, self.tmp.name, OTHER, transfer_parent=True)
        with self.assertRaises(RuntimeError):
            self.pickup.accept_return(**self.args,
                                      acceptance_token=receipt["acceptance_token"])
        self.assertEqual(self.record.terminal_evidence, "monitor_pickup_ready")

    def test_failed_and_cancelled_diagnostics_have_no_acceptance_token(self):
        self.record.terminal_phase = "failed"
        self.record.error_class = "provider_failed"
        with mock.patch.object(self.providers, "validate", return_value=True):
            failed = self.pickup.read_return(**self.args)
        self.assertEqual(failed["receipt_state"], "failed")
        self.assertEqual(failed["diagnostic"]["error_class"], "provider_failed")
        self.assertIsNone(failed["acceptance_token"])
        self.record.terminal_phase = "cancelled"
        with mock.patch.object(self.providers, "validate", return_value=True):
            cancelled = self.pickup.read_return(**self.args)
        self.assertEqual(cancelled["receipt_state"], "cancelled")
        self.assertIsNone(cancelled["acceptance_token"])

    def test_authenticated_reader_exact_route_and_disabled_default(self):
        server = codex_reader_server.CodexReaderServer(("127.0.0.1", 0), "reader-secret",
            opencode_pickup=self.pickup, dispatcher=self.dispatcher)
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.addCleanup(worker.join, 2)
        url = f"http://127.0.0.1:{server.server_port}/v1/relay/opencode/read"
        body = json.dumps(self.args).encode("utf-8")
        request = urllib.request.Request(url, data=body, method="POST", headers={
            "Authorization": server.expected_authorization,
            "Content-Type": "application/json",
        })
        with urllib.request.urlopen(request, timeout=2) as response:
            payload = json.loads(response.read().decode("utf-8"))
        self.assertEqual(payload["result"]["assistant_message"]["id"], "msg_exact")
        unauthorized = urllib.request.Request(url, data=body, method="POST", headers={
            "Content-Type": "application/json",
        })
        with self.assertRaises(urllib.error.HTTPError) as denied:
            urllib.request.urlopen(unauthorized, timeout=2)
        self.assertEqual(denied.exception.code, 401)
        duplicate_body = json.dumps(self.args).replace(
            '"workspace":', '"workspace":"duplicate","workspace":', 1
        ).encode("utf-8")
        duplicate = urllib.request.Request(url, data=duplicate_body, method="POST", headers={
            "Authorization": server.expected_authorization,
            "Content-Type": "application/json",
        })
        with self.assertRaises(urllib.error.HTTPError) as rejected:
            urllib.request.urlopen(duplicate, timeout=2)
        self.assertEqual(rejected.exception.code, 400)
        with mock.patch.object(opencode_bridge, "EXTERNAL_SERVER_MODE", True), \
             mock.patch.object(opencode_bridge, "CODEX_READER_URL",
                               f"http://127.0.0.1:{server.server_port}"), \
             mock.patch.object(opencode_bridge, "SERVER_PASSWORD", "unrelated-native-secret"), \
             mock.patch.object(opencode_bridge, "_read_shared_password", return_value="reader-secret"), \
             mock.patch.object(opencode_bridge, "ensure_server", return_value={"healthy": True}):
            rpc = opencode_bridge.handle_rpc({
                "jsonrpc": "2.0", "id": 11, "method": "tools/call",
                "params": {"name": "opencode_read_return", "arguments": self.args},
            })
            self.assertFalse(rpc["result"]["isError"])
            exact = rpc["result"]["structuredContent"]
            accepted = opencode_bridge.handle_rpc({
                "jsonrpc": "2.0", "id": 12, "method": "tools/call",
                "params": {"name": "opencode_accept_return", "arguments": {
                    **self.args, "acceptance_token": exact["acceptance_token"]}},
            })
            self.assertFalse(accepted["result"]["isError"])
            self.assertTrue(accepted["result"]["structuredContent"]["accepted"])
        disabled = codex_reader_server.CodexReaderServer(("127.0.0.1", 0), "reader-secret")
        disabled.server_close()
        self.assertIsNone(disabled.opencode_pickup)


if __name__ == "__main__":
    unittest.main()
