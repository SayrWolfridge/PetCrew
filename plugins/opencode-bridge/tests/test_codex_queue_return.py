from __future__ import annotations

from datetime import datetime, timezone
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))
import codex_relay as codex
import desktop_queue
import opencode_relay as relay
import relay_providers as providers
import return_journal as journal

SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
TARGET = "01a00000-0000-7000-8000-bde56cf77467"
OTHER = "01a00000-0000-7000-8000-6fa30b6bc173"
MESSAGE = "01a00000-0000-7000-8000-793341d21069"
COMPLETION = "completion:" + "e" * 64
ANCHOR = {"turn_id": None, "item_hashes": {}}


class CodexQueueReturnTests(unittest.TestCase):
    def setUp(self):
        self.assertNotEqual(SOURCE, TARGET)
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.env = mock.patch.dict(os.environ, {"LOCALAPPDATA": str(self.root)})
        self.env.start()
        self.addCleanup(self.env.stop)
        self.anchor = mock.patch.object(codex, "capture_thread_anchor",
                                        return_value={"turn_id": None, "item_hashes": {}})
        self.anchor.start()
        self.addCleanup(self.anchor.stop)
        journal._GLOBAL_JOURNAL.__init__()
        self.factory = mock.patch.object(journal, "_PRODUCTION_DISPATCHER", None)
        self.factory.start()
        self.addCleanup(self.factory.stop)
        self.publisher = mock.patch.object(journal, "_status_publisher",
                                           return_value=(202, ""))
        self.events = self.publisher.start()
        self.addCleanup(self.publisher.stop)
        self.engine = journal.production_dispatcher()
        # This suite retains the exact per-receipt compatibility transport.
        # The new production/coalesced factory is exercised by its own real
        # shared-journal integration suite, including consume/read/accept.
        self.engine._coalesced_queue = False
        self.engine._status_probe = mock.Mock(side_effect=AssertionError("no app server probe"))
        self.engine._runner = mock.Mock(side_effect=AssertionError("no headless writer"))
        self.exe = self.root / "codex.exe"
        self.exe.touch()
        self.engine._queue_config = mock.Mock(return_value=self.exe)
        self.engine._queue_runner = mock.Mock(return_value=desktop_queue.QueueEvidence(
            accepted=True, queue_message_id=MESSAGE, exit_code=0, spawned=True))
        self.binding, created, rollback = codex.register_binding(
            TARGET, SOURCE, str(self.root), "cursor-before-send", 0, dict(ANCHOR))
        self.assertTrue(created)
        self.assertRegex(rollback, r"^[0-9a-f]{64}$")
        self.assertTrue(codex.confirm_binding(TARGET, self.binding["binding_id"], rollback))
        self.assertEqual(
            codex.binding_status(TARGET)["return_state"], "armed")
        self.assertFalse(codex.binding_status(TARGET)["pending_confirmation"])
        self.event = dict(provider="codex", cursor=1, completion_id=COMPLETION,
                          session_id=self.binding["opaque_target_session_id"],
                          agent_id="turn:" + "b" * 64, phase="completed",
                          completed_at=datetime.now(timezone.utc).isoformat())

    def record(self, completion_id=COMPLETION):
        return next(r for r in journal.get_journal().all_records()
                    if r.completion_id == completion_id)

    def queue_args(self):
        return self.engine._queue_runner.call_args.args

    def assert_no_off_route(self):
        self.engine._runner.assert_not_called()
        self.engine._status_probe.assert_not_called()

    def intake(self, completion_id):
        event = dict(self.event, completion_id=completion_id)
        fields = providers.lookup_event(event)
        self.assertIsNotNone(fields)
        return self.engine.intake_return(**fields)

    def general_config(self, **updates):
        config = self.root / "opencode-bridge" / "relay" / "desktop-queue.json"
        config.parent.mkdir(parents=True, exist_ok=True)
        settings = dict(schema_version=1, enabled=True, all_bound_sources=True,
                        codex_executable=str(self.exe), source_task_ids=[],
                        paused_source_task_ids=[])
        settings.update(updates)
        config.write_text(json.dumps(settings), encoding="utf-8")
        self.engine._queue_config = desktop_queue.config_for_source

    def test_fresh_codex_completion_queues_one_parent_send(self):
        self.assertEqual(codex.binding_status(TARGET)["return_state"], "armed")
        self.assertEqual(relay.process_completion_record(self.event), "queued")
        record = self.record()
        self.assertEqual(record.provider, "codex")
        self.assertEqual(record.source_task_id, SOURCE)
        self.assertEqual(record.codex_thread_id, TARGET)
        self.assertEqual(record.queue_message_id, MESSAGE)
        self.assertEqual(record.delivery_transport, "desktop_queue")
        self.assertEqual(record.lifecycle, journal.FINISHED)
        self.assertEqual(record.terminal_evidence, "desktop_queue_accepted")
        self.assertTrue(record.bookkeeping_closed)
        args = self.queue_args()
        self.assertEqual(args[0], self.exe)
        self.assertEqual(args[1], SOURCE)
        self.assertEqual(args[3], str(self.root.resolve()))
        prompt = args[2]
        self.assertIn("codex_read_return", prompt)
        self.assertIn("codex_accept_return", prompt)
        self.assertIn(SOURCE, prompt)
        self.assertIn(TARGET, prompt)
        self.assertIn(COMPLETION, prompt)
        self.assertEqual(self.engine._queue_runner.call_count, 1)
        self.assert_no_off_route()
        binding = codex._read_binding(self.binding["opaque_target_session_id"])
        self.assertEqual(binding["return_state"], "consumed")
        self.assertFalse(codex.binding_status(TARGET)["pending_confirmation"])
        self.assertIn(COMPLETION, binding["attempted_completion_ids"])
        self.assertIn(COMPLETION, binding["delivered_completion_ids"])
        notices = [c.args[0] for c in self.events.call_args_list
                   if c.args[0]["payload"]["task"]["title"] == "Возврат поставлен в очередь Codex"]
        self.assertEqual(len(notices), 1)
        self.assertEqual(notices[0]["payload"]["navigation"]["target"], SOURCE)
        self.assertNotIn("PetCrew Relay received",
                         journal._journal_path(journal._source_key(SOURCE)).read_text())

    def test_repeat_and_reload_produce_zero_extra_sends(self):
        self.assertEqual(relay.process_completion_record(self.event), "queued")
        self.assertEqual(relay.process_completion_record(self.event), "unrouted")
        self.engine.recover()
        journal.get_journal().__init__()
        self.engine.recover()
        self.assertEqual(relay.process_completion_record(self.event), "unrouted")
        self.engine.drain_source(SOURCE)
        self.assertEqual(self.engine._queue_runner.call_count, 1)
        self.assert_no_off_route()

    def test_concurrent_duplicates_produce_one_send(self):
        with ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(lambda _: relay.process_completion_record(self.event), range(16)))
        self.assertEqual(self.engine._queue_runner.call_count, 1)
        self.assert_no_off_route()

    def test_queue_off_uses_exact_saved_codex_pickup(self):
        self.engine._queue_config.return_value = None
        self.assertEqual(relay.process_completion_record(self.event), "pickup_ready")
        record = self.record()
        self.assertEqual(record.lifecycle, journal.FINISHED)
        self.assertEqual(record.terminal_evidence, "monitor_pickup_ready")
        self.assertIsNone(record.queue_message_id)
        self.assertTrue(record.bookkeeping_closed)
        self.engine._queue_runner.assert_not_called()
        self.assert_no_off_route()
        titles = [c.args[0]["payload"]["task"]["title"]
                  for c in self.events.call_args_list]
        self.assertIn("Результат Codex сохранён — напишите задаче забрать его", titles)
        self.assertNotIn("Результат OpenCode сохранён — напишите задаче забрать его", titles)
        pickup = [c.args[0] for c in self.events.call_args_list
                  if c.args[0]["payload"]["task"]["title"]
                  == "Результат Codex сохранён — напишите задаче забрать его"]
        self.assertEqual(len(pickup), 1)
        self.assertEqual(pickup[0]["payload"]["navigation"]["target"], SOURCE)
        self.assertEqual(relay.process_completion_record(self.event), "unrouted")

    def test_paused_and_disabled_config_keep_exact_manual_pickup(self):
        self.general_config(paused_source_task_ids=[SOURCE])
        self.assertEqual(relay.process_completion_record(self.event), "pickup_ready")
        self.assertEqual(self.record().terminal_evidence, "monitor_pickup_ready")
        self.general_config(enabled=False)
        self.engine.recover()
        self.engine.drain_source(SOURCE)
        self.assertEqual(self.engine._queue_runner.call_count, 0)
        self.assert_no_off_route()

    def test_wrong_source_is_rejected_before_wal_and_send(self):
        record = self.intake("completion:" + "a" * 64)
        result = self.engine._queue_return(record, OTHER,
                                           providers.prompt, self.exe)
        self.assertEqual(result.lifecycle, journal.FAILED)
        self.assertEqual(result.error_class, "stale_binding")
        self.assertTrue(result.bookkeeping_closed)
        self.engine._queue_runner.assert_not_called()
        self.assert_no_off_route()

    def test_wrong_target_is_rejected_and_never_rewritten(self):
        record = self.intake("completion:" + "b" * 64)
        record.codex_thread_id = OTHER
        result = self.engine._queue_return(record, SOURCE,
                                           providers.prompt, self.exe)
        self.assertEqual(result.lifecycle, journal.FAILED)
        self.assertEqual(result.error_class, "stale_binding")
        self.assertEqual(result.codex_thread_id, OTHER)
        self.engine._queue_runner.assert_not_called()
        self.assert_no_off_route()

    def test_unknown_provider_is_rejected_without_validate_error(self):
        record = self.intake("completion:" + "c" * 64)
        record.provider = "mystery"
        result = self.engine._queue_return(record, SOURCE,
                                           providers.prompt, self.exe)
        self.assertEqual(result.lifecycle, journal.FAILED)
        self.assertEqual(result.error_class, "stale_binding")
        self.engine._queue_runner.assert_not_called()
        self.assert_no_off_route()

    def test_stale_binding_transfer_is_rejected(self):
        record = self.intake("completion:" + "d" * 64)
        codex.register_binding(TARGET, OTHER, str(self.root),
                               "cursor-after-transfer", 1, dict(ANCHOR),
                               transfer_parent=True)
        result = self.engine._queue_return(record, SOURCE,
                                           providers.prompt, self.exe)
        self.assertEqual(result.lifecycle, journal.FAILED)
        self.assertEqual(result.error_class, "stale_binding")
        self.engine._queue_runner.assert_not_called()
        self.assert_no_off_route()

    def test_next_generation_binding_rejects_old_record(self):
        record = self.intake("completion:" + "f" * 64)
        codex.register_binding(TARGET, SOURCE, str(self.root),
                               "cursor-after-update", 2, dict(ANCHOR))
        result = self.engine._queue_return(record, SOURCE,
                                           providers.prompt, self.exe)
        self.assertEqual(result.lifecycle, journal.FAILED)
        self.assertEqual(result.error_class, "stale_binding")
        self.assertEqual(record.binding_generation, self.binding["binding_id"])
        self.engine._queue_runner.assert_not_called()
        self.assert_no_off_route()

    def test_detached_parent_sends_nothing(self):
        record = self.intake("completion:" + "9" * 64)
        codex.detach_binding(TARGET, SOURCE)
        result = self.engine._queue_return(record, SOURCE,
                                           providers.prompt, self.exe)
        self.assertEqual(result.lifecycle, journal.FAILED)
        self.assertEqual(result.error_class, "stale_binding")
        self.assertEqual(relay.process_completion_record(self.event), "unrouted")
        self.engine._queue_runner.assert_not_called()
        self.assert_no_off_route()

    def test_invalid_event_shapes_send_nothing(self):
        for override in ({"phase": "working"},
                         {"agent_id": ""},
                         {"completion_id": "arbitrary"},
                         {"session_id": codex._opaque_thread_id(SOURCE)},
                         {"completed_at": "2000-01-01T00:00:00+00:00"}):
            with self.subTest(**override):
                self.assertEqual(
                    relay.process_completion_record(dict(self.event, **override)),
                    "unrouted")
        self.assertEqual(journal.get_journal().all_records(), [])
        self.engine._queue_runner.assert_not_called()
        self.assert_no_off_route()

    def test_completion_claimable_auto_confirms_before_explicit_confirmation(self):
        early, changed, rollback = codex.register_binding(
            TARGET, SOURCE, str(self.root), "cursor-before-early-terminal", 0,
            dict(ANCHOR))
        self.assertTrue(changed)
        self.assertRegex(rollback, r"^[0-9a-f]{64}$")
        status = codex.binding_status(TARGET)
        self.assertEqual(status["binding_id"], early["binding_id"])
        self.assertEqual(status["return_state"], "prepared")
        self.assertIn(status["return_state"], {"prepared", "armed"})
        self.assertTrue(status["pending_confirmation"])
        event = dict(self.event, completed_at=datetime.now(timezone.utc).isoformat())
        self.assertEqual(relay.process_completion_record(event), "queued")
        claimed = codex._read_binding(early["opaque_target_session_id"])
        self.assertEqual(claimed["return_state"], "consumed")
        self.assertIn(COMPLETION, claimed["attempted_completion_ids"])
        self.assertTrue(any(anchor["completion_id"] == COMPLETION
                            for anchor in claimed["receipt_anchors"]))
        self.assertIsNone(codex._read_rollback(early["opaque_target_session_id"]))
        self.assertFalse(codex.confirm_binding(TARGET, early["binding_id"], rollback))
        status = codex.binding_status(TARGET)
        self.assertEqual(status["binding_id"], early["binding_id"])
        self.assertEqual(status["return_state"], "consumed")
        self.assertFalse(status["pending_confirmation"])
        self.assertEqual(self.engine._queue_runner.call_count, 1)
        self.assert_no_off_route()

    def test_parent_only_transfer_never_routes_a_terminal(self):
        transfer = codex.transfer_return_parent(
            TARGET, self.binding["binding_id"], OTHER, str(self.root),
            transfer_parent=True)
        self.assertEqual(transfer["return_state"], "parent_only")
        self.assertFalse(transfer["return_armed"])
        self.assertTrue(transfer["binding_changed"])
        binding = codex._read_binding(self.binding["opaque_target_session_id"])
        self.assertEqual(binding["return_state"], "parent_only")
        self.assertNotEqual(binding["binding_id"], self.binding["binding_id"])
        event = dict(self.event, completed_at=datetime.now(timezone.utc).isoformat())
        self.assertFalse(codex._completion_is_current(event, binding))
        self.assertIsNone(providers.lookup_event(event))
        self.assertEqual(relay.process_completion_record(event), "unrouted")
        self.assertEqual(journal.get_journal().all_records(), [])
        self.engine._queue_runner.assert_not_called()
        self.assert_no_off_route()

    def test_unknown_queue_outcome_stays_uncertain_without_retry(self):
        self.engine._queue_runner.return_value = desktop_queue.QueueEvidence(
            False, exit_code=1, error_class="timeout", spawned=True)
        self.assertEqual(relay.process_completion_record(self.event), "failed")
        record = self.record()
        self.assertEqual(record.lifecycle, journal.UNCERTAIN)
        self.assertFalse(record.bookkeeping_closed)
        self.assertIsNone(record.queue_message_id)
        self.engine.recover()
        self.engine.drain_source(SOURCE)
        self.assertEqual(relay.process_completion_record(self.event), "unrouted")
        self.assertEqual(self.engine._queue_runner.call_count, 1)
        self.assert_no_off_route()

    def test_queue_config_change_during_publication_falls_back_to_pickup(self):
        self.engine._queue_config.side_effect = [self.exe, None]
        self.assertEqual(relay.process_completion_record(self.event), "pickup_ready")
        record = self.record()
        self.assertEqual(record.terminal_evidence, "monitor_pickup_ready")
        self.assertEqual(record.error_class, "queue_admission_changed")
        self.engine._queue_runner.assert_not_called()
        self.assert_no_off_route()


if __name__ == "__main__":
    unittest.main()
