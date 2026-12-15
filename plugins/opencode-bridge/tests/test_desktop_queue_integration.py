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
import desktop_queue
import opencode_relay as relay
import return_journal as journal

SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
OTHER = "01a00000-0000-7000-8000-bde56cf77467"
MESSAGE = "01a00000-0000-7000-8000-793341d21069"
COMPLETION = "completion:" + "e" * 64


class DesktopQueueIntegrationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.env = mock.patch.dict(os.environ, {"LOCALAPPDATA": str(self.root)})
        self.env.start()
        self.addCleanup(self.env.stop)
        journal._GLOBAL_JOURNAL.__init__()
        self.factory = mock.patch.object(journal, "_PRODUCTION_DISPATCHER", None)
        self.factory.start()
        self.addCleanup(self.factory.stop)
        self.publisher = mock.patch.object(journal, "_status_publisher", return_value=(202, ""))
        self.events = self.publisher.start()
        self.addCleanup(self.publisher.stop)
        self.engine = journal.production_dispatcher()
        # Preserve the existing per-receipt WAL/launch compatibility checks.
        # Production coalescing has separate shared-factory lifecycle coverage.
        self.engine._coalesced_queue = False
        self.engine._status_probe = mock.Mock(side_effect=AssertionError("no app server probe"))
        self.engine._runner = mock.Mock(side_effect=AssertionError("no headless writer"))
        self.exe = self.root / "codex.exe"
        self.exe.touch()
        self.engine._queue_config = mock.Mock(return_value=self.exe)
        self.engine._queue_runner = mock.Mock(return_value=desktop_queue.QueueEvidence(
            accepted=True, queue_message_id=MESSAGE, exit_code=0, spawned=True))
        self.binding, _, _ = relay.register_binding("ses_queue_test", str(self.root), SOURCE)
        self.event = dict(provider="opencode", cursor=1, completion_id=COMPLETION,
                          session_id=self.binding["opaque_session_id"], phase="completed",
                          completed_at=datetime.now(timezone.utc).isoformat())

    def record(self):
        return next(r for r in journal.get_journal().all_records() if r.completion_id == COMPLETION)

    def general_config(self, **updates):
        config = self.root / "opencode-bridge" / "relay" / "desktop-queue.json"
        config.parent.mkdir(parents=True, exist_ok=True)
        settings = dict(schema_version=1, enabled=True, all_bound_sources=True,
                        codex_executable=str(self.exe), source_task_ids=[],
                        paused_source_task_ids=[])
        settings.update(updates)
        config.write_text(json.dumps(settings), encoding="utf-8")
        self.engine._queue_config = desktop_queue.config_for_source

    def test_general_mode_routes_exact_bound_source_once_without_listing_it(self):
        self.general_config()
        self.assertEqual(relay.process_completion_record(self.event), "queued")
        self.assertEqual(self.record().source_task_id, SOURCE)
        self.assertEqual(self.record().queue_message_id, MESSAGE)
        self.engine.recover()
        self.assertEqual(relay.process_completion_record(self.event), "unrouted")
        self.engine._queue_runner.assert_called_once()
        self.assertEqual(self.engine._queue_runner.call_args.args[1], SOURCE)
        self.assert_no_old_route()

    def test_managed_mode_queues_through_currently_selected_cli_once(self):
        selected = self.root / "current-desktop" / "codex.exe"
        self.general_config(codex_executable_mode="desktop_managed")
        with mock.patch.object(desktop_queue.desktop_cli, "resolve_desktop_cli", return_value=selected) as resolve:
            self.assertEqual(relay.process_completion_record(self.event), "queued")
            self.assertEqual(self.record().terminal_evidence, "desktop_queue_accepted")
            self.assertEqual(self.engine._queue_runner.call_args.args[0], selected)
            self.assertEqual(relay.process_completion_record(self.event), "unrouted")
            self.engine._queue_runner.assert_called_once()
            self.assertEqual(resolve.call_count, 2)

    def test_managed_cli_rotation_at_second_admission_preserves_exact_pickup(self):
        selected = self.root / "current-desktop" / "codex.exe"
        rotated = self.root / "next-desktop" / "codex.exe"
        self.general_config(codex_executable_mode="desktop_managed")
        with mock.patch.object(desktop_queue.desktop_cli, "resolve_desktop_cli",
                               side_effect=[selected, rotated]) as resolve:
            self.assertEqual(relay.process_completion_record(self.event), "pickup_ready")
            self.assertEqual(self.record().terminal_evidence, "monitor_pickup_ready")
            self.assertEqual(self.record().error_class, "queue_admission_changed")
            self.engine._queue_runner.assert_not_called()
            self.assertEqual(resolve.call_count, 2)

    def test_general_mode_does_not_admit_unbound_or_detached_events(self):
        self.general_config()
        self.assertEqual(relay.process_completion_record(dict(self.event, session_id="unknown")), "unrouted")
        relay.detach_binding("ses_queue_test", SOURCE)
        self.assertEqual(relay.process_completion_record(self.event), "unrouted")
        self.engine._queue_runner.assert_not_called()

    def test_general_mode_pause_and_off_still_use_manual_pickup(self):
        self.general_config(paused_source_task_ids=[SOURCE])
        self.assertEqual(relay.process_completion_record(self.event), "pickup_ready")
        self.general_config(enabled=False)
        self.engine.recover()
        self.engine._queue_runner.assert_not_called()

    def test_enabling_general_mode_does_not_replay_historical_manual_result(self):
        self.general_config(all_bound_sources=False)
        self.assertEqual(relay.process_completion_record(self.event), "pickup_ready")
        self.general_config()
        self.engine.recover()
        self.engine.drain_source(SOURCE)
        relay.process_completion_record(self.event)
        self.engine._queue_runner.assert_not_called()
        self.assertEqual(self.record().terminal_evidence, "monitor_pickup_ready")

    def assert_no_old_route(self):
        self.engine._runner.assert_not_called()
        self.engine._status_probe.assert_not_called()

    def test_exact_receipt_queues_once_and_survives_reload(self):
        def submit(exe, source, prompt, workspace):
            # Verify durable intent, not merely mutated memory, before spawn.
            data = json.loads(journal._journal_path(journal._source_key(SOURCE)).read_text())
            self.assertEqual(data["records"][0]["lifecycle"], "launching")
            self.assertEqual(data["records"][0]["delivery_transport"], "desktop_queue")
            self.assertEqual(source, SOURCE)
            self.assertEqual(workspace, str(self.root.resolve()))
            self.assertIn(COMPLETION, prompt)
            return desktop_queue.QueueEvidence(True, MESSAGE, 0, spawned=True)
        self.engine._queue_runner.side_effect = submit
        self.assertEqual(relay.process_completion_record(self.event), "queued")
        record = self.record()
        self.assertEqual(record.terminal_evidence, "desktop_queue_accepted")
        self.assertEqual(record.queue_message_id, MESSAGE)
        self.assertTrue(record.bookkeeping_closed)
        binding = relay._read_binding(self.binding["opaque_session_id"])
        self.assertIn(COMPLETION, binding["delivered_completion_ids"])
        self.assertEqual(relay.process_completion_record(self.event), "unrouted")
        self.engine.recover()
        journal.get_journal().__init__()
        self.engine.recover()
        self.assertEqual(relay.process_completion_record(self.event), "unrouted")
        self.engine._queue_runner.assert_called_once()
        self.assert_no_old_route()
        notices = [c.args[0] for c in self.events.call_args_list
                   if c.args[0]["payload"]["task"]["title"] == "Возврат поставлен в очередь Codex"]
        self.assertEqual(len(notices), 1)
        self.assertEqual(notices[0]["payload"]["return_receipt"]["completion_id"], COMPLETION)
        persisted = journal._journal_path(journal._source_key(SOURCE)).read_text()
        self.assertNotIn("PetCrew Relay received", persisted)

    def test_concurrent_duplicate_events_produce_one_send(self):
        with ThreadPoolExecutor(max_workers=8) as pool:
            list(pool.map(lambda _: relay.process_completion_record(self.event), range(16)))
        self.engine._queue_runner.assert_called_once()
        self.assert_no_old_route()

    def test_unknown_result_never_retries_on_terminal_or_recovery(self):
        self.engine._queue_runner.return_value = desktop_queue.QueueEvidence(
            False, exit_code=1, error_class="timeout", spawned=True)
        self.assertEqual(relay.process_completion_record(self.event), "failed")
        self.assertEqual(self.record().lifecycle, journal.UNCERTAIN)
        self.assertFalse(self.record().bookkeeping_closed)
        self.engine.recover()
        self.engine.drain_source(SOURCE)
        relay.process_completion_record(self.event)
        self.engine._queue_runner.assert_called_once()
        self.assertTrue(any(c.args[0]["payload"].get("return_receipt", {}).get("completion_id") == COMPLETION
                            for c in self.events.call_args_list))
        self.assert_no_old_route()

    def test_spawn_failure_uses_manual_pickup_without_marking_delivery(self):
        self.engine._queue_runner.return_value = desktop_queue.QueueEvidence(
            False, error_class="spawn_failed", spawned=False)
        self.assertEqual(relay.process_completion_record(self.event), "pickup_ready")
        self.assertEqual(self.record().terminal_evidence, "monitor_pickup_ready")
        binding = relay._read_binding(self.binding["opaque_session_id"])
        self.assertNotIn(COMPLETION, binding["delivered_completion_ids"])
        self.engine.recover()
        self.engine._queue_runner.assert_called_once()
        self.assert_no_old_route()

    def test_enable_does_not_replay_historical_manual_job(self):
        self.engine._queue_config.return_value = None
        self.assertEqual(relay.process_completion_record(self.event), "pickup_ready")
        self.engine._queue_config.return_value = self.exe
        self.engine.recover()
        self.engine.drain_source(SOURCE)
        relay.process_completion_record(self.event)
        self.engine._queue_runner.assert_not_called()
        self.assertEqual(self.record().terminal_evidence, "monitor_pickup_ready")

    def test_paused_source_remains_manual(self):
        config = self.root / "opencode-bridge" / "relay" / "desktop-queue.json"
        config.parent.mkdir(parents=True, exist_ok=True)
        config.write_text(json.dumps(dict(schema_version=1, enabled=True,
                            codex_executable=str(self.exe), source_task_ids=[SOURCE],
                            paused_source_task_ids=[SOURCE])), encoding="utf-8")
        self.engine._queue_config = desktop_queue.config_for_source
        self.assertEqual(relay.process_completion_record(self.event), "pickup_ready")
        self.engine._queue_runner.assert_not_called()

    def test_early_invalid_and_stale_binding_send_nothing(self):
        self.assertEqual(relay.process_completion_record(dict(self.event, phase="working")), "unrouted")
        self.assertEqual(relay.process_completion_record(dict(self.event, completion_id=None)), "unrouted")
        def detach(source):
            relay.detach_binding("ses_queue_test", source)
            return self.exe
        self.engine._queue_config.side_effect = detach
        relay.process_completion_record(self.event)
        self.engine._queue_runner.assert_not_called()

    def test_finished_crash_window_closes_provider_once_without_resend(self):
        complete = self.engine._providers.complete
        with mock.patch.object(self.engine._providers, "complete", return_value=False):
            relay.process_completion_record(self.event)
        self.assertFalse(self.record().bookkeeping_closed)
        with mock.patch.object(self.engine._providers, "complete", wraps=complete) as close:
            self.engine.recover()
            self.engine.recover()
            close.assert_called_once()
        self.assertTrue(self.record().bookkeeping_closed)
        self.engine._queue_runner.assert_called_once()

    def test_restart_after_launch_marks_uncertain_without_send(self):
        record = self.engine.intake_return(**self.engine._providers.lookup_event(self.event))
        self.engine._claim(record)
        journal.get_journal().transition(record.job_id, journal.LAUNCHING, delivery_transport="desktop_queue")
        self.engine.recover()
        self.assertEqual(record.lifecycle, journal.UNCERTAIN)
        self.engine.drain_source(SOURCE)
        self.engine._queue_runner.assert_not_called()
        self.assertEqual(record.error_class, "process_restart")

    def test_journal_failure_before_launch_spawns_nothing(self):
        real_transition = journal.get_journal().transition
        def transition(*args, **kwargs):
            if args[1] == journal.LAUNCHING:
                raise OSError("injected disk failure")
            return real_transition(*args, **kwargs)
        with mock.patch.object(journal.get_journal(), "transition", side_effect=transition):
            with self.assertRaises(OSError):
                relay.process_completion_record(self.event)
        self.engine._queue_runner.assert_not_called()

    def test_journal_failure_after_acceptance_recovers_uncertain_without_resend(self):
        real_persist = journal.SourceJournal._persist
        def persist(source):
            if any(r.terminal_evidence == "desktop_queue_accepted" for r in source.records):
                raise OSError("injected post-acceptance disk failure")
            return real_persist(source)
        with mock.patch.object(journal.SourceJournal, "_persist", persist):
            with self.assertRaises(OSError):
                relay.process_completion_record(self.event)
        journal.get_journal().__init__()
        self.engine._recovered = False
        self.engine.recover()
        self.assertEqual(self.record().lifecycle, journal.UNCERTAIN)
        self.assertIsNone(self.record().queue_message_id)
        relay.process_completion_record(self.event)
        self.engine.drain_source(SOURCE)
        self.engine._queue_runner.assert_called_once()

    def test_runner_exception_remains_uncertain(self):
        self.engine._queue_runner.side_effect = RuntimeError("private output")
        self.assertEqual(relay.process_completion_record(self.event), "failed")
        self.assertEqual(self.record().error_class, "runner_exception")
        self.assertEqual(self.record().lifecycle, journal.UNCERTAIN)
        self.assertNotIn("private output", journal._journal_path(journal._source_key(SOURCE)).read_text())

    def test_detach_during_launch_status_publication_does_not_send(self):
        def publish(event):
            if self.record().lifecycle == journal.LAUNCHING:
                relay.detach_binding("ses_queue_test", SOURCE)
            return 202, ""
        self.events.side_effect = publish
        self.assertEqual(relay.process_completion_record(self.event), "failed")
        self.assertEqual(self.record().error_class, "stale_binding")
        self.engine._queue_runner.assert_not_called()

    def test_pause_after_wal_before_spawn_becomes_manual(self):
        self.engine._queue_config.side_effect = [self.exe, None]
        self.assertEqual(relay.process_completion_record(self.event), "pickup_ready")
        self.engine._queue_runner.assert_not_called()
        self.assertEqual(self.record().error_class, "queue_admission_changed")


if __name__ == "__main__":
    unittest.main()
