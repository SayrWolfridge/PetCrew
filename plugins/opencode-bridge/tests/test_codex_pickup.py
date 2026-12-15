from __future__ import annotations

import hashlib
import hmac
import importlib
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))

import desktop_queue

SOURCE = "01a00000-0000-7000-8000-dc670399ebf7"
TARGET = "01a00000-0000-7000-8000-bde56cf77467"
OTHER = "01a00000-0000-7000-8000-6fa30b6bc173"
COMPLETION = "completion:" + "a" * 64
QUEUE_MESSAGE = "01a00000-0000-7000-8000-793341d21069"


class CodexPickupTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.env = mock.patch.dict(os.environ, {"LOCALAPPDATA": self.tmp.name})
        self.env.start()
        self.addCleanup(self.env.stop)
        self.codex = importlib.import_module("codex_relay")
        self.providers = importlib.import_module("relay_providers")
        self.journal_module = importlib.import_module("return_journal")
        self.pickup_module = importlib.reload(importlib.import_module("codex_pickup"))
        anchor = mock.patch.object(self.codex, "capture_thread_anchor",
                                  return_value={"turn_id": None, "item_hashes": {}})
        anchor.start()
        self.addCleanup(anchor.stop)
        self.journal = self.journal_module.ReturnJournal()
        self.runner = mock.Mock(side_effect=AssertionError("pickup must never run a model"))
        self.events = []
        self.dispatcher = self.journal_module.ReturnDispatcher(
            self.journal, providers=self.providers, status_probe=lambda _: "active",
            runner=self.runner, publisher=self.publish)
        binding = self.codex.register_binding(TARGET, SOURCE, self.tmp.name, "cursor", 0,
                                              {"turn_id": None, "item_hashes": {}})[0]
        event = dict(provider="codex", cursor=1, session_id=binding["opaque_target_session_id"],
                     agent_id="turn:" + hashlib.sha256(b"exact-turn").hexdigest(),
                     completion_id=COMPLETION, phase="completed",
                     completed_at=datetime.now(timezone.utc).isoformat())
        self.dispatcher.process_event(event)
        self.record = self.journal.all_records()[0]
        self.delta = dict(matching_terminal_turn=True, terminal_turn_id="exact-turn",
                          turns=[{"turn_id": "exact-turn", "items": [{"type": "agentMessage",
                                  "text": "PRIVATE_ANSWER_NOT_FOR_STORAGE"}]}])
        self.reader = mock.Mock(side_effect=lambda *_a, **_k: self.delta.copy())
        self.pickup = self.pickup_module.CodexPickup("test-password", dispatcher=self.dispatcher,
                                                   reader=self.reader)
        self.args = dict(source_thread_id=SOURCE, workspace=self.tmp.name,
                         target_thread_id=TARGET, completion_id=COMPLETION)

    def publish(self, event):
        self.events.append(event)
        return 202, ""

    def read(self):
        return self.pickup.read_return(**self.args)

    def accept(self, token):
        return self.pickup.accept_return(**self.args, acceptance_token=token)

    def test_read_only_then_exact_acceptance_closes_same_card_without_runner(self):
        before = self.journal_module._journal_path(self.record.source_key).read_bytes()
        listed = self.pickup.list_returns(SOURCE, self.tmp.name)
        self.assertEqual(listed["returns"][0]["completion_id"], COMPLETION)
        result = self.read()
        self.assertEqual(before, self.journal_module._journal_path(self.record.source_key).read_bytes())
        self.assertEqual(self.record.lifecycle, "waiting")
        self.assertNotIn(COMPLETION, self.codex._read_binding(self.record.session_id)["delivered_completion_ids"])
        accepted = self.accept(result["acceptance_token"])
        self.assertTrue(accepted["accepted"])
        self.assertTrue(accepted["card_updated"])
        self.assertEqual(self.record.lifecycle, "finished")
        self.assertTrue(self.record.bookkeeping_closed)
        self.assertIn(COMPLETION, self.codex._read_binding(self.record.session_id)["delivered_completion_ids"])
        self.assertEqual(self.events[-1]["payload"]["phase"], "completed")
        self.assertFalse(self.events[-1]["payload"]["result"]["unread"])
        self.assertEqual(self.events[-1]["agent_id"], self.events[0]["agent_id"])
        self.assertEqual(self.pickup.list_returns(SOURCE, self.tmp.name)["returns"], [])
        self.runner.assert_not_called()
        self.assertNotIn("PRIVATE_ANSWER", self.journal_module._journal_path(self.record.source_key).read_text())

    def test_duplicate_acceptance_is_idempotent(self):
        token = self.read()["acceptance_token"]
        self.accept(token)
        sequence = self.record.sequence
        count = len(self.events)
        self.assertTrue(self.accept(token)["already_accepted"])
        self.assertEqual(sequence, self.record.sequence)
        self.assertEqual(count, len(self.events))
        self.runner.assert_not_called()

    def test_v1_acceptance_token_bytes_remain_compatible(self):
        receipt = self.pickup.read_return(**self.args)
        delta = self.delta
        digest = hashlib.sha256(json.dumps(
            delta["turns"], ensure_ascii=False, sort_keys=True, separators=(",", ":")
        ).encode("utf-8")).hexdigest()
        identity = [self.record.job_id, self.record.binding_generation,
                    self.record.source_task_id, self.record.codex_thread_id,
                    str(Path(self.tmp.name).resolve()), self.record.completion_id,
                    self.record.cursor, self.record.agent_id,
                    self.record.terminal_phase, digest]
        key = hashlib.sha256(b"codex-pickup-v1\0test-password").digest()
        expected = hmac.new(
            key, json.dumps(identity, separators=(",", ":")).encode("utf-8"),
            hashlib.sha256,
        ).hexdigest()
        self.assertEqual(receipt["acceptance_token"], expected)

    def test_wrong_token_or_changed_delta_does_not_mutate(self):
        token = self.read()["acceptance_token"]
        for candidate in ("b" * 64, token):
            if candidate == token:
                self.delta["turns"][0]["items"][0]["text"] = "changed"
            with self.assertRaises(ValueError):
                self.accept(candidate)
            self.assertEqual(self.record.lifecycle, "waiting")
            self.assertFalse(self.record.bookkeeping_closed)

    def test_wrong_source_workspace_or_generation_fails_closed(self):
        token = self.read()["acceptance_token"]
        with self.assertRaises(RuntimeError):
            self.pickup.read_return(**{**self.args, "source_thread_id": OTHER})
        with tempfile.TemporaryDirectory() as other:
            with self.assertRaises(RuntimeError):
                self.pickup.read_return(**{**self.args, "workspace": other})
        self.codex.transfer_return_parent(TARGET, self.record.binding_generation,
                                         OTHER, self.tmp.name, transfer_parent=True)
        with self.assertRaises(RuntimeError):
            self.accept(token)
        self.assertEqual(self.record.lifecycle, "waiting")

    def test_busy_lock_and_started_return_refuse_manual_acceptance(self):
        token = self.read()["acceptance_token"]
        lock = self.journal.get_source_lock(SOURCE)
        lock.acquire()
        try:
            result = []
            def attempt():
                try:
                    self.accept(token)
                except RuntimeError as error:
                    result.append(str(error))
            thread = threading.Thread(target=attempt)
            thread.start()
            thread.join(timeout=2)
            self.assertFalse(thread.is_alive())
            self.assertIn("busy", result[0])
        finally:
            lock.release()
        self.journal.transition(self.record.job_id, "launching")
        self.journal.transition(self.record.job_id, "running", turn_id="started")
        self.assertIsNone(self.read()["acceptance_token"])
        with self.assertRaises(RuntimeError):
            self.accept(token)

    def test_old_receipt_acceptance_does_not_replace_newer_source_card(self):
        token = self.read()["acceptance_token"]
        newer = self.dispatcher.intake_return("codex", SOURCE, "completion:" + "b" * 64,
            "different-generation", codex_thread_id=OTHER, workspace=self.tmp.name)
        count = len(self.events)
        self.assertFalse(self.accept(token)["card_updated"])
        self.assertEqual(len(self.events), count)
        self.assertEqual(newer.lifecycle, "waiting")
        self.runner.assert_not_called()

    def test_publication_failure_retains_outbox_and_does_not_repeat_acceptance(self):
        token = self.read()["acceptance_token"]
        self.dispatcher._publisher = mock.Mock(side_effect=OSError("offline"))
        self.assertTrue(self.accept(token)["accepted"])
        self.assertTrue(list(self.journal_module.outbox_dir().glob("*/*.json")))
        self.dispatcher._publisher = self.publish
        self.assertTrue(self.accept(token)["already_accepted"])
        self.assertFalse(list(self.journal_module.outbox_dir().glob("*/*.json")))
        self.runner.assert_not_called()

    def test_real_mcp_stdio_http_read_then_accept_and_duplicate(self):
        from codex_reader_server import CodexReaderServer, CodexReaderHandler

        class FixtureHandler(CodexReaderHandler):
            def do_GET(handler):
                if handler.path == "/global/health":
                    if handler._require_authorization():
                        handler._send_json(200, {"healthy": True, "version": "fixture"})
                else:
                    super().do_GET()

        server = CodexReaderServer(("127.0.0.1", 0), "test-password")
        server.RequestHandlerClass = FixtureHandler
        server.pickup = self.pickup
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        root = Path(__file__).parents[1]
        environment = {**os.environ, "OPENCODE_BRIDGE_PASSWORD": "test-password",
            "OPENCODE_BRIDGE_EXTERNAL_URL": f"http://127.0.0.1:{server.server_port}",
            "CODEX_READER_URL": f"http://127.0.0.1:{server.server_port}",
            "PYTHONUTF8": "1", "PYTHONDONTWRITEBYTECODE": "1", "NO_PROXY": "127.0.0.1,localhost"}
        process = subprocess.Popen([sys.executable, "-B", str(root / "scripts/opencode_bridge.py"), "mcp"],
            cwd=root, env=environment, text=True, encoding="utf-8", stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        try:
            def call(index, name, args):
                request = dict(jsonrpc="2.0", id=index, method="tools/call",
                               params=dict(name=name, arguments=args))
                process.stdin.write(json.dumps(request) + "\n")
                process.stdin.flush()
                result = json.loads(process.stdout.readline())["result"]
                self.assertFalse(result["isError"], result)
                return result["structuredContent"]
            pending = call(1, "codex_list_returns", dict(source_thread_id=SOURCE, workspace=self.tmp.name))
            self.assertEqual(pending["returns"][0]["completion_id"], COMPLETION)
            receipt = call(2, "codex_read_return", self.args)
            self.assertTrue(receipt["delta"]["matching_terminal_turn"])
            self.assertEqual(self.record.lifecycle, "waiting")
            args = {**self.args, "acceptance_token": receipt["acceptance_token"]}
            self.assertTrue(call(3, "codex_accept_return", args)["card_updated"])
            self.assertTrue(call(4, "codex_accept_return", args)["already_accepted"])
            self.runner.assert_not_called()
        finally:
            process.stdin.close()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
            process.stdout.close()
            process.stderr.close()
            server.shutdown()
            server.server_close()
            worker.join(timeout=2)

    def test_crash_before_provider_completion_recovers_without_model(self):
        token = self.read()["acceptance_token"]
        with mock.patch.object(self.providers, "complete", side_effect=RuntimeError("crash")):
            with self.assertRaises(RuntimeError):
                self.accept(token)
        self.assertEqual(self.record.lifecycle, "finished")
        self.assertFalse(self.record.bookkeeping_closed)
        reloaded = self.journal_module.ReturnJournal()
        recovery = self.journal_module.ReturnDispatcher(reloaded, providers=self.providers,
            runner=self.runner, publisher=self.publish)
        self.assertEqual(recovery.recover(), [])
        self.assertTrue(reloaded.all_records()[0].bookkeeping_closed)
        self.runner.assert_not_called()


class SavedQueuePickupTests(unittest.TestCase):
    """Exact read/accept for a Codex receipt whose transport already finished."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.env = mock.patch.dict(os.environ, {"LOCALAPPDATA": self.tmp.name})
        self.env.start()
        self.addCleanup(self.env.stop)
        self.codex = importlib.import_module("codex_relay")
        self.providers = importlib.import_module("relay_providers")
        self.journal_module = importlib.import_module("return_journal")
        self.pickup_module = importlib.reload(importlib.import_module("codex_pickup"))
        anchor = mock.patch.object(self.codex, "capture_thread_anchor",
                                   return_value={"turn_id": None, "item_hashes": {}})
        anchor.start()
        self.addCleanup(anchor.stop)
        self.journal = self.journal_module.ReturnJournal()
        self.runner = mock.Mock(side_effect=AssertionError("no headless writer"))
        self.probe = mock.Mock(side_effect=AssertionError("no status probe"))
        self.events = []
        self.exe = Path(self.tmp.name) / "codex.exe"
        self.exe.touch()
        self.dispatcher = self.journal_module.ReturnDispatcher(
            self.journal, providers=self.providers, status_probe=self.probe,
            runner=self.runner, publisher=self.publish,
            monitor_pickup_providers=set(self.journal_module.QUEUE_RETURN_PROVIDERS),
            queue_config=mock.Mock(return_value=self.exe),
            queue_runner=mock.Mock(return_value=desktop_queue.QueueEvidence(
                accepted=True, queue_message_id=QUEUE_MESSAGE, exit_code=0, spawned=True)))
        binding = self.codex.register_binding(TARGET, SOURCE, self.tmp.name, "cursor", 0,
                                              {"turn_id": None, "item_hashes": {}})[0]
        self.event = dict(provider="codex", cursor=1,
                          session_id=binding["opaque_target_session_id"],
                          agent_id="turn:" + hashlib.sha256(b"exact-turn").hexdigest(),
                          completion_id=COMPLETION, phase="completed",
                          completed_at=datetime.now(timezone.utc).isoformat())
        self.delta = dict(matching_terminal_turn=True, terminal_turn_id="exact-turn",
                          turns=[{"turn_id": "exact-turn", "items": [{"type": "agentMessage",
                                  "text": "PRIVATE_ANSWER_NOT_FOR_STORAGE"}]}])
        self.reader = mock.Mock(side_effect=lambda *_a, **_k: self.delta.copy())
        self.pickup = self.pickup_module.CodexPickup("test-password", dispatcher=self.dispatcher,
                                                     reader=self.reader)
        self.args = dict(source_thread_id=SOURCE, workspace=self.tmp.name,
                         target_thread_id=TARGET, completion_id=COMPLETION)

    def publish(self, event):
        self.events.append(event)
        return 202, ""

    def read(self):
        return self.pickup.read_return(**self.args)

    def accept(self, token):
        return self.pickup.accept_return(**self.args, acceptance_token=token)

    def record(self):
        return next(r for r in self.journal.all_records() if r.completion_id == COMPLETION)

    def assert_accepted(self, record):
        self.assertEqual(record.lifecycle, "finished")
        self.assertEqual(record.terminal_evidence, "source_pickup_accepted")
        self.assertTrue(record.bookkeeping_closed)
        self.assertIn(COMPLETION,
                      self.codex._read_binding(record.session_id)["delivered_completion_ids"])
        self.assertEqual(self.events[-1]["payload"]["phase"], "completed")
        self.assertFalse(self.events[-1]["payload"]["result"]["unread"])
        self.assertEqual(self.pickup.list_returns(SOURCE, self.tmp.name)["returns"], [])
        self.runner.assert_not_called()
        self.probe.assert_not_called()
        self.assertNotIn("PRIVATE_ANSWER",
                         self.journal_module._journal_path(record.source_key).read_text())

    def test_enabled_queue_saved_receipt_reads_and_accepts_once(self):
        self.assertEqual(self.dispatcher.process_event(self.event), "queued")
        record = self.record()
        self.assertEqual(record.terminal_evidence, "desktop_queue_accepted")
        self.assertEqual(record.delivery_transport, "desktop_queue")
        self.assertEqual(record.queue_message_id, QUEUE_MESSAGE)
        self.assertTrue(record.bookkeeping_closed)
        listed = self.pickup.list_returns(SOURCE, self.tmp.name)
        self.assertEqual(listed["returns"][0]["completion_id"], COMPLETION)
        result = self.read()
        self.assertTrue(result["matching_terminal_receipt"])
        self.assertIsNotNone(result["acceptance_token"])
        with self.assertRaises(ValueError):
            self.accept("b" * 64)
        self.assertEqual(record.terminal_evidence, "desktop_queue_accepted")
        accepted = self.accept(result["acceptance_token"])
        self.assertTrue(accepted["accepted"])
        self.assertTrue(accepted["card_updated"])
        self.assert_accepted(record)
        count, sequence = len(self.events), record.sequence
        self.assertTrue(self.accept(result["acceptance_token"])["already_accepted"])
        self.assertEqual(len(self.events), count)
        self.assertEqual(record.sequence, sequence)
        self.dispatcher._queue_runner.assert_called_once()
        self.assertEqual(self.dispatcher._queue_runner.call_args.args[1], SOURCE)

    def test_queue_off_saved_receipt_reads_and_accepts(self):
        self.dispatcher._queue_config = mock.Mock(return_value=None)
        self.assertEqual(self.dispatcher.process_event(self.event), "pickup_ready")
        record = self.record()
        self.assertEqual(record.terminal_evidence, "monitor_pickup_ready")
        self.assertIsNone(record.queue_message_id)
        self.assertTrue(record.bookkeeping_closed)
        self.dispatcher._queue_runner.assert_not_called()
        result = self.read()
        self.assertTrue(result["matching_terminal_receipt"])
        self.assertIsNotNone(result["acceptance_token"])
        accepted = self.accept(result["acceptance_token"])
        self.assertTrue(accepted["accepted"])
        self.assertTrue(accepted["card_updated"])
        self.assert_accepted(record)

    def test_uncertain_receipt_offers_no_token_and_cannot_accept(self):
        self.dispatcher._queue_runner = mock.Mock(return_value=desktop_queue.QueueEvidence(
            False, exit_code=1, error_class="timeout", spawned=True))
        self.assertEqual(self.dispatcher.process_event(self.event), "failed")
        record = self.record()
        self.assertEqual(record.lifecycle, "uncertain")
        self.assertEqual(self.pickup.list_returns(SOURCE, self.tmp.name)["returns"], [])
        self.assertIsNone(self.read()["acceptance_token"])
        with self.assertRaises(RuntimeError):
            self.accept("c" * 64)
        self.assertEqual(record.lifecycle, "uncertain")
        self.assertEqual(record.error_class, "timeout")
        self.assertFalse(record.bookkeeping_closed)

    def test_started_saved_receipt_offers_no_token(self):
        self.assertEqual(self.dispatcher.process_event(self.event), "queued")
        record = self.record()
        record.turn_id = "started"
        record.turn_started_at = datetime.now(timezone.utc).isoformat()
        self.assertIsNone(self.read()["acceptance_token"])
        with self.assertRaises(RuntimeError):
            self.accept("d" * 64)
        self.assertEqual(record.terminal_evidence, "desktop_queue_accepted")
        self.runner.assert_not_called()
        self.probe.assert_not_called()

    def test_saved_accept_keeps_newer_card_visible(self):
        self.assertEqual(self.dispatcher.process_event(self.event), "queued")
        token = self.read()["acceptance_token"]
        newer = self.dispatcher.intake_return("codex", SOURCE, "completion:" + "b" * 64,
            "different-generation", codex_thread_id=OTHER, workspace=self.tmp.name)
        count = len(self.events)
        accepted = self.accept(token)
        self.assertTrue(accepted["accepted"])
        self.assertFalse(accepted["card_updated"])
        self.assertEqual(len(self.events), count)
        self.assertEqual(newer.lifecycle, "waiting")
        self.assertEqual(self.record().terminal_evidence, "source_pickup_accepted")
        self.runner.assert_not_called()
        self.probe.assert_not_called()

    def test_bad_queue_id_is_not_offered_for_acceptance(self):
        self.assertEqual(self.dispatcher.process_event(self.event), "queued")
        record = self.record()
        record.queue_message_id = "not-a-uuid"
        self.assertFalse(self.pickup._eligible(record))
        self.assertIsNone(self.read()["acceptance_token"])
        with self.assertRaises(RuntimeError):
            self.accept("e" * 64)


if __name__ == "__main__":
    unittest.main()
