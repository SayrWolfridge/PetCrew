from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import hashlib
import inspect
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
import uuid
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))
import desktop_queue
import relay_providers
import return_journal as journal

SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
OTHER = "01a00000-0000-7000-8000-6fa30b6bc173"
TARGET = "01a00000-0000-7000-8000-bde56cf77467"
QUEUE_ID = "01a00000-0000-7000-8000-793341d21069"


class Providers:
    """Injected exact binding owner; no provider or live journal writes."""

    def __init__(self):
        self.routes = {}
        self.generations = {}
        self.attempted = set()
        self.delivered = set()
        self.complete_calls = []

    def lookup_event(self, event):
        route = self.routes.get(event.get("completion_id"))
        if route is None or event["completion_id"] in self.attempted:
            return None
        return dict(route)

    def validate(self, record):
        return (self.generations.get(record.session_id) == record.binding_generation
                and record.completion_id in self.routes)

    def claim(self, record):
        if not self.validate(record):
            return False
        self.attempted.add(record.completion_id)
        return True

    def complete(self, record):
        self.complete_calls.append(record.completion_id)
        if not self.validate(record):
            return False
        self.delivered.add(record.completion_id)
        return True

    def prompt(self, record):
        return record.completion_id

    def source_matches_event(self, source, event):
        return relay_providers.source_matches_event(source, event)


class CoalescedDispatcherTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        patch = mock.patch.dict(os.environ, LOCALAPPDATA=str(self.root))
        patch.start()
        self.addCleanup(patch.stop)
        self.journal = journal.ReturnJournal()
        self.providers = Providers()
        self.calls = []
        self.published = []
        self.admission = self.root / "codex.exe"
        self.callback = None
        self.runner = self.accepted
        options = dict(providers=self.providers, queue_config=lambda _source: self.admission,
                       queue_runner=lambda *args: self.runner(*args),
                       publisher=lambda event: (self.published.append(event) or (202, "")),
                       on_state_change=lambda record: self.callback(record) if self.callback else None,
                       monitor_pickup_providers={"codex", "opencode"},
                       status_probe=mock.Mock(side_effect=AssertionError("status probe")),
                       runner=mock.Mock(side_effect=AssertionError("headless run")))
        # Frozen behavior probe also runs on the old class, so its failure is the
        # actual second queue call rather than an unsupported constructor option.
        if "coalesced_queue" in inspect.signature(journal.ReturnDispatcher).parameters:
            options["coalesced_queue"] = True
        self.engine = journal.ReturnDispatcher(self.journal, **options)
        self.engine._coalesced_queue = True

    def accepted(self, *args):
        self.calls.append(args)
        queue_id = str(uuid.UUID(int=uuid.UUID(QUEUE_ID).int + len(self.calls) - 1))
        return desktop_queue.QueueEvidence(accepted=True, queue_message_id=queue_id,
                                            exit_code=0, spawned=True)

    def event(self, number, provider="opencode", source=SOURCE):
        completion = "completion:" + format(number, "064x")
        session = "session:" + hashlib.sha256(f"{provider}-{number}".encode()).hexdigest()
        generation = f"generation-{number}"
        self.providers.generations[session] = generation
        self.providers.routes[completion] = dict(
            provider=provider, source_task_id=source, completion_id=completion,
            binding_generation=generation, cursor=number, terminal_phase="completed",
            workspace=str(self.root), session_id=session,
            opencode_session_id=f"ses_{number}" if provider == "opencode" else "",
            codex_thread_id=source if provider == "opencode" else TARGET,
            agent_id="turn:" + "f" * 64, completed_at=datetime.now(timezone.utc).isoformat())
        return dict(provider=provider, completion_id=completion, cursor=number,
                    session_id=session, phase="completed", agent_id="turn:" + "f" * 64,
                    completed_at=datetime.now(timezone.utc).isoformat())

    def terminal(self, number=900, source=SOURCE):
        return dict(provider="codex", session_id="session:" + hashlib.sha256(source.encode()).hexdigest(),
                    cursor=number, phase="completed", completion_id="completion:" + format(number, "064x"),
                    agent_id="turn:" + "a" * 64, completed_at=datetime.now(timezone.utc).isoformat())

    def record(self, event):
        return next(r for r in self.journal.all_records() if r.completion_id == event["completion_id"])

    def snapshot(self, source=SOURCE):
        return self.journal.source_wake_snapshot(source)

    def pickup(self, source=SOURCE):
        state = self.journal.update_source_wake(source, "status")
        notice = state["notice"]["notice_id"]
        self.journal.update_source_wake(source, "consume_notice", notice)
        return self.journal.update_source_wake(source, "list_pending")

    def test_frozen_two_fresh_results_have_one_queue_notice(self):
        first, second = self.event(1), self.event(2, "codex")
        self.engine.process_event(first)
        self.engine.process_event(second)
        self.assertEqual(len(self.calls), 1)
        self.assertEqual(self.journal.update_source_wake(SOURCE, "status")["pending_count"], 2)
        self.assertEqual(self.record(second).terminal_evidence, "monitor_pickup_ready")
        self.assertNotIn(second["completion_id"], self.providers.delivered)

    def test_concurrent_fresh_receipts_one_lease(self):
        events = [self.event(n, "codex" if n % 2 else "opencode") for n in range(1, 9)]
        with ThreadPoolExecutor(max_workers=4) as pool:
            list(pool.map(self.engine.process_event, events))
        self.assertEqual(len(self.calls), 1)
        self.assertEqual(len(self.snapshot()["receipts"]), 8)
        self.assertEqual(len([n for n in self.snapshot()["notices"] if not n["closed"]]), 1)
        self.assertEqual(len(self.providers.complete_calls), 1)

    def test_queue_io_releases_global_lock_and_other_source_progresses(self):
        entered, release = threading.Event(), threading.Event()
        original = self.accepted
        def blocked(*args):
            if args[1] == SOURCE:
                entered.set()
                self.assertTrue(release.wait(5))
            return original(*args)
        self.runner = blocked
        first, other = self.event(1), self.event(2, source=OTHER)
        with ThreadPoolExecutor(max_workers=2) as pool:
            pending = pool.submit(self.engine.process_event, first)
            self.assertTrue(entered.wait(5))
            try:
                self.assertEqual(pool.submit(self.engine.process_event, other).result(5), "queued")
            finally:
                release.set()
            self.assertEqual(pending.result(5), "queued")
        self.assertEqual(len(self.calls), 2)

    def test_persisted_intent_and_metadata_only_prompt_before_queue(self):
        def inspect_queue(*args):
            path = journal._journal_path(journal._source_key(SOURCE))
            data = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(data["source_wake"]["notices"][-1]["queue_state"], "prepared")
            self.assertEqual(self.record(event).lifecycle, journal.LAUNCHING)
            self.assertIn("relay_consume_notice", args[2])
            self.assertIn("relay_list_returns", args[2])
            self.assertNotIn(event["completion_id"], args[2])
            self.assertNotIn(str(self.root), args[2])
            return self.accepted(*args)
        event = self.event(1)
        self.runner = inspect_queue
        self.assertEqual(self.engine.process_event(event), "queued")

    def test_generation_transfer_during_wal_suppresses_spawn(self):
        event = self.event(1)
        def transfer(record):
            if record.lifecycle == journal.LAUNCHING:
                self.providers.generations[record.session_id] = "transferred"
        self.callback = transfer
        self.assertEqual(self.engine.process_event(event), "pickup_ready")
        self.assertEqual(self.calls, [])
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "retained_manual")
        self.assertEqual(self.providers.complete_calls, [])

    def test_post_wal_receipt_validation_failure_has_provider_reason(self):
        event = self.event(19, 'codex')
        self.callback = lambda record: self.providers.routes.pop(record.completion_id, None) if record.lifecycle == journal.LAUNCHING else None
        self.assertEqual(self.engine.process_event(event), 'pickup_ready')
        self.assertEqual(self.calls, [])
        self.assertEqual(self.record(event).error_class, 'stale_binding')

    def test_admission_pause_during_wal_suppresses_spawn(self):
        self.callback = lambda record: setattr(self, "admission", None) if record.lifecycle == journal.LAUNCHING else None
        self.assertEqual(self.engine.process_event(self.event(1)), "pickup_ready")
        self.assertEqual(self.calls, [])

    def test_unknown_spawn_retains_uncertain_with_zero_retries(self):
        event = self.event(1)
        def unknown(*args):
            self.calls.append(args)
            raise TimeoutError("unknown spawn")
        self.runner = unknown
        self.assertEqual(self.engine.process_event(event), "failed")
        self.assertEqual(self.record(event).lifecycle, journal.UNCERTAIN)
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "uncertain")
        self.pickup()
        self.engine.process_event(self.terminal())
        self.engine.process_event(self.event(2))
        self.engine.recover()
        self.assertEqual(len(self.calls), 1)
        self.assertEqual(len(self.snapshot()["receipts"]), 2)

    def test_proven_no_spawn_retains_manual(self):
        event = self.event(1)
        self.runner = lambda *args: desktop_queue.QueueEvidence(error_class="spawn_failed", spawned=False)
        self.assertEqual(self.engine.process_event(event), "pickup_ready")
        self.assertEqual(self.record(event).lifecycle, journal.FINISHED)
        self.assertEqual(self.providers.complete_calls, [])
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "retained_manual")

    def test_exact_source_terminal_retries_proven_no_spawn_once(self):
        event = self.event(1)
        attempts = []
        def no_spawn(*args):
            attempts.append(args)
            return desktop_queue.QueueEvidence(error_class="spawn_failed", spawned=False)
        self.runner = no_spawn
        self.assertEqual(self.engine.process_event(event), "pickup_ready")
        notice_id = self.snapshot()["notices"][-1]["notice_id"]
        self.runner = self.accepted
        terminal = self.terminal(901)
        self.engine.process_event(terminal)
        self.assertEqual(len(attempts), 1)
        notice = self.snapshot()["notices"][-1]
        self.assertEqual(notice["notice_id"], notice_id)
        self.assertEqual(notice["queue_state"], "queued")
        self.engine.process_event(terminal)
        self.engine.process_event(self.terminal(902))
        self.assertEqual(len(attempts) + len(self.calls), 2)

    def test_terminal_before_consume_foreign_and_duplicate_do_not_spawn(self):
        self.engine.process_event(self.event(1))
        second = self.event(2)
        self.engine.process_event(second)
        before = self.snapshot()
        self.engine.process_event(self.terminal(source=OTHER))
        self.assertEqual(self.snapshot(), before)
        terminal = self.terminal()
        self.engine.process_event(terminal)
        self.assertEqual(len(self.calls), 1)
        self.pickup()
        # This token was already recorded while unconsumed.
        self.engine.process_event(terminal)
        self.assertEqual(len(self.calls), 1)

    def test_consumed_observed_read_failure_preserved_new_delta_once(self):
        first, observed = self.event(1), self.event(2)
        self.engine.process_event(first)
        self.engine.process_event(observed)
        listed = self.pickup()
        self.assertEqual(listed["count"], 2)
        late = self.event(3)
        self.engine.process_event(late)
        self.engine.process_event(self.terminal())
        self.assertEqual(len(self.calls), 2)
        self.assertEqual(self.record(late).terminal_evidence, "desktop_queue_accepted")
        self.assertEqual(self.record(late).lifecycle, journal.FINISHED)
        self.assertEqual(self.record(observed).terminal_evidence, "monitor_pickup_ready")
        self.assertEqual(len(self.snapshot()["receipts"]), 3)
        self.engine.process_event(self.terminal())
        self.assertEqual(len(self.calls), 2)
        notice = self.snapshot()["notices"][-1]
        self.assertEqual(len(notice["receipts"]), 1)
        self.assertIn(self.record(late).job_id, notice["receipts"][0])

    def test_delta_revalidates_each_canonical_member(self):
        self.engine.process_event(self.event(1))
        self.pickup()
        second, third = self.event(2), self.event(3)
        self.engine.process_event(second)
        self.engine.process_event(third)
        self.providers.generations[second["session_id"]] = "transfer"
        self.engine.process_event(self.terminal())
        self.assertEqual(len(self.calls), 1)
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "retained_manual")
        self.assertEqual(self.record(third).terminal_evidence, "monitor_pickup_ready")

    def test_recovery_never_enrolls_historical_manual_or_retries_prepared(self):
        historical = self.event(1)
        record = self.journal.intake(**self.providers.routes[historical["completion_id"]])
        self.engine.recover()
        self.engine.drain_source(SOURCE)
        self.assertEqual(record.terminal_evidence, "monitor_pickup_ready")
        self.assertIsNone(self.snapshot())
        self.assertEqual(self.calls, [])
        fresh = self.event(2)
        self.engine.process_event(fresh)
        record = self.record(fresh)
        self.journal.mark_bookkeeping(record.job_id, closed=False)
        manual = self.event(3)
        self.engine.process_event(manual)
        manual_record = self.record(manual)
        manual_record.bookkeeping_closed = False
        self.providers.complete_calls.clear()
        self.engine.recover()
        self.assertNotIn(manual["completion_id"], self.providers.complete_calls)
        self.assertEqual(len(self.calls), 1)

    def test_prepared_wal_failure_keeps_receipt_and_blocks_submission(self):
        event = self.event(1)
        original = journal.SourceJournal._persist
        def fail_prepared(source):
            if source.source_wake and source.source_wake.status(SOURCE)["notice"] is not None:
                raise OSError("prepared write fixture")
            return original(source)
        with mock.patch.object(journal.SourceJournal, "_persist", fail_prepared):
            with self.assertRaises(OSError):
                self.engine.process_event(event)
        self.assertEqual(self.calls, [])
        self.assertEqual(self.journal.update_source_wake(SOURCE, "status")["pending_count"], 1)
        self.assertEqual(self.snapshot()["notices"], [])
        self.engine.process_event(event)
        self.engine.recover()
        self.engine.drain_source(SOURCE)
        self.assertEqual(self.calls, [])

    def test_launch_wal_failure_rolls_back_record_retains_manual_lease(self):
        event = self.event(1)
        original = journal.SourceJournal._persist
        def fail_launch(source):
            if any(r.lifecycle == journal.LAUNCHING for r in source.records):
                raise OSError("launch write fixture")
            return original(source)
        with mock.patch.object(journal.SourceJournal, "_persist", fail_launch):
            with self.assertRaises(OSError):
                self.engine.process_event(event)
        self.assertEqual(self.calls, [])
        record = self.record(event)
        self.assertEqual(record.lifecycle, journal.WAITING)
        self.assertIsNone(record.delivery_transport)
        self.assertIsNone(record.launched_at)
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "retained_manual")
        self.engine.drain_source(SOURCE)
        self.assertEqual(record.lifecycle, journal.FINISHED)
        self.assertEqual(self.calls, [])

    def test_submission_wal_failure_restart_retains_uncertain_zero_retries(self):
        event = self.event(1)
        original = journal.SourceJournal._persist
        def fail_queued(source):
            notice = source.source_wake.status(SOURCE)["notice"] if source.source_wake else None
            if notice and notice["queue_state"] == "queued":
                raise OSError("submission write fixture")
            return original(source)
        with mock.patch.object(journal.SourceJournal, "_persist", fail_queued):
            with self.assertRaises(OSError):
                self.engine.process_event(event)
        self.assertEqual(len(self.calls), 1)
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "prepared")
        self.journal = journal.ReturnJournal()
        self.engine._journal = self.journal
        self.engine._recovered = False
        self.engine.recover()
        self.assertEqual(self.record(event).lifecycle, journal.UNCERTAIN)
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "uncertain")
        self.engine.process_event(self.terminal())
        self.engine.process_event(self.event(2))
        self.assertEqual(len(self.calls), 1)

    def test_delta_metadata_failure_preserves_row_pointer_and_notice_proof(self):
        self.engine.process_event(self.event(1))
        self.pickup()
        event = self.event(2)
        self.engine.process_event(event)
        record = self.record(event)
        source = self.journal._get_journal(record.source_key)
        before = record.to_dict()
        old_pointer = source.records[-1]
        original = journal.SourceJournal._persist
        def fail_metadata(owner):
            if record.terminal_evidence == "desktop_queue_accepted":
                raise OSError("metadata write fixture")
            return original(owner)
        with mock.patch.object(journal.SourceJournal, "_persist", fail_metadata):
            with self.assertRaises(OSError):
                self.engine.process_event(self.terminal())
        self.assertEqual(len(self.calls), 2)
        self.assertEqual(record.to_dict(), before)
        self.assertIs(source.records[-1], old_pointer)
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "queued")
        saved = json.loads(journal._journal_path(record.source_key).read_text(encoding="utf-8"))
        self.assertEqual(saved["records"][-1], before)
        self.engine.process_event(self.terminal())
        self.engine.recover()
        self.assertEqual(len(self.calls), 2)

    def test_delta_ambiguous_keeps_finished_manual_record(self):
        self.engine.process_event(self.event(1))
        self.pickup()
        event = self.event(2)
        self.engine.process_event(event)
        record = self.record(event)
        def ambiguous(*args):
            self.calls.append(args)
            return desktop_queue.QueueEvidence(error_class="queue_timeout", spawned=True)
        self.runner = ambiguous
        self.engine.process_event(self.terminal())
        self.assertEqual(record.lifecycle, journal.FINISHED)
        self.assertEqual(record.terminal_evidence, "monitor_pickup_ready")
        self.assertIsNone(record.delivery_transport)
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "uncertain")
        self.assertNotIn(event["completion_id"], self.providers.complete_calls)

    def test_older_delta_metadata_preserves_newer_source_card(self):
        self.engine.process_event(self.event(1))
        self.pickup()
        old = self.event(2)
        self.engine.process_event(old)
        newer = self.event(3)
        def concurrent(*args):
            self.engine.process_event(newer)
            return self.accepted(*args)
        self.runner = concurrent
        self.engine.process_event(self.terminal())
        self.assertEqual(len(self.calls), 2)
        self.assertEqual(self.record(old).terminal_evidence, "desktop_queue_accepted")
        self.assertEqual(self.record(newer).terminal_evidence, "monitor_pickup_ready")
        latest = self.record(newer)
        self.assertEqual(self.published[-1]["sequence"], latest.sequence)
        self.assertEqual(self.journal._get_journal(latest.source_key).records[-1].job_id, latest.job_id)

    def test_manual_resolution_then_future_fresh_delta_progresses(self):
        def unknown(*args):
            self.calls.append(args)
            return desktop_queue.QueueEvidence(error_class="queue_timeout", spawned=True)
        self.runner = unknown
        self.engine.process_event(self.event(1))
        listed = self.pickup()
        self.journal.update_source_wake(SOURCE, "resolve_notice_manual", listed["notice_id"])
        self.runner = self.accepted
        fresh = self.event(2)
        self.assertEqual(self.engine.process_event(fresh), "queued")
        self.assertEqual(len(self.calls), 2)
        self.assertEqual(len(self.snapshot()["receipts"]), 2)

    def test_malformed_accepted_uuid_is_uncertain(self):
        self.runner = lambda *args: desktop_queue.QueueEvidence(accepted=True,
            queue_message_id="bad-id", exit_code=0, spawned=True)
        event = self.event(1)
        self.assertEqual(self.engine.process_event(event), "failed")
        self.assertEqual(self.record(event).lifecycle, journal.UNCERTAIN)
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "uncertain")
        self.assertEqual(self.providers.complete_calls, [])

    def test_transfer_before_claim_has_no_engine_enrollment(self):
        event = self.event(1)
        self.providers.generations[event["session_id"]] = "transferred"
        self.assertEqual(self.engine.process_event(event), "stale")
        self.assertEqual(self.record(event).lifecycle, journal.FAILED)
        self.assertIsNone(self.snapshot())
        self.assertEqual(self.calls, [])

    def test_acceptance_bookkeeping_recovery_only_for_measured_queue(self):
        event = self.event(1)
        original_complete = self.providers.complete
        self.providers.complete = lambda record: False
        self.engine.process_event(event)
        self.assertFalse(self.record(event).bookkeeping_closed)
        manual = self.event(2)
        self.engine.process_event(manual)
        self.record(manual).bookkeeping_closed = False
        self.providers.complete = original_complete
        self.engine.recover()
        self.assertEqual(self.providers.complete_calls, [event["completion_id"]])
        self.assertTrue(self.record(event).bookkeeping_closed)
        self.assertFalse(self.record(manual).bookkeeping_closed)
        self.assertEqual(len(self.calls), 1)

    def test_status_reconnect_and_terminal_without_fresh_input_submit_zero(self):
        self.engine.recover()
        self.engine.reconcile_startup(SOURCE)
        self.engine.publish_pending()
        self.engine.process_event(self.terminal())
        self.assertIsNone(self.snapshot())
        self.assertEqual(self.calls, [])

    def test_closed_observed_read_failure_manual_context_restores_ack(self):
        self.engine.process_event(self.event(1))
        second = self.event(2)
        self.engine.process_event(second)
        old = self.pickup()
        self.engine.process_event(self.terminal())
        self.assertIsNone(self.journal.update_source_wake(SOURCE, "status")["notice"])
        manual = self.journal.update_source_wake(SOURCE, "open_manual_pickup")
        self.assertTrue(manual["created"])
        listed = self.journal.update_source_wake(SOURCE, "list_pending")
        receipt = next(r for r in listed["receipts"] if r["completion_id"] == second["completion_id"])
        accepted = self.journal.update_source_wake(SOURCE, "acknowledge_receipt", receipt, verified=True)
        self.assertTrue(accepted["acknowledged"])
        self.assertNotEqual(listed["notice_id"], old["notice_id"])
        self.assertEqual(len(self.calls), 1)

    def test_intake_callback_newer_member_suppresses_old_card_updates(self):
        first, second = self.event(1), self.event(2)
        def callback(record):
            if record.completion_id == first["completion_id"] and record.lifecycle == journal.LAUNCHING:
                self.callback = None
                self.engine.process_event(second)
        self.callback = callback
        self.engine.process_event(first)
        self.assertEqual(len(self.calls), 1)
        self.assertEqual(self.record(first).terminal_evidence, "desktop_queue_accepted")
        self.assertEqual(self.record(second).terminal_evidence, "monitor_pickup_ready")
        self.assertEqual(self.published[-1]["sequence"], self.record(second).sequence)

    def test_default_false_preserves_legacy_queue_per_receipt(self):
        self.engine._coalesced_queue = False
        self.engine.process_event(self.event(1))
        self.engine.process_event(self.event(2))
        self.assertEqual(len(self.calls), 2)
        self.assertIsNone(self.snapshot())

    def test_claim_marker_failure_restores_cache_and_prevents_enrollment(self):
        event = self.event(1)
        original = journal.SourceJournal._persist
        def fail_claim(source):
            if any(r.claimed for r in source.records):
                raise OSError("claim flag fixture")
            return original(source)
        with mock.patch.object(journal.SourceJournal, "_persist", fail_claim):
            with self.assertRaises(OSError):
                self.engine.process_event(event)
        self.assertFalse(self.record(event).claimed)
        self.assertIsNone(self.snapshot())
        self.assertEqual(self.calls, [])
        self.assertIn(event["completion_id"], self.providers.attempted)

    def test_close_marker_failure_restores_flag_with_queue_proof_retained(self):
        event = self.event(1)
        original = journal.SourceJournal._persist
        def fail_close(source):
            if any(r.bookkeeping_closed for r in source.records):
                raise OSError("close flag fixture")
            return original(source)
        with mock.patch.object(journal.SourceJournal, "_persist", fail_close):
            with self.assertRaises(OSError):
                self.engine.process_event(event)
        record = self.record(event)
        self.assertFalse(record.bookkeeping_closed)
        self.assertEqual(record.terminal_evidence, "desktop_queue_accepted")
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "queued")
        self.engine.recover()
        self.assertTrue(record.bookkeeping_closed)
        self.assertEqual(len(self.calls), 1)

    def test_provider_claim_transfer_rechecked_before_engine_enrollment(self):
        event = self.event(1)
        original = self.providers.claim
        def transfer(record):
            claimed = original(record)
            self.providers.generations[record.session_id] = "transferred"
            return claimed
        self.providers.claim = transfer
        self.assertEqual(self.engine.process_event(event), "stale")
        self.assertEqual(self.record(event).lifecycle, journal.FAILED)
        self.assertIsNone(self.snapshot())
        self.assertEqual(self.calls, [])

    def test_prequeue_callback_exception_keeps_proven_manual_result(self):
        event = self.event(1)
        def fail(record):
            if record.lifecycle == journal.LAUNCHING:
                self.callback = None
                raise RuntimeError("owner callback fixture")
        self.callback = fail
        with self.assertRaises(RuntimeError):
            self.engine.process_event(event)
        self.assertEqual(self.calls, [])
        self.assertEqual(self.record(event).lifecycle, journal.FINISHED)
        self.assertEqual(self.record(event).terminal_evidence, "monitor_pickup_ready")
        self.assertEqual(self.snapshot()["notices"][-1]["queue_state"], "retained_manual")
        self.engine.recover()
        self.assertEqual(self.providers.complete_calls, [])

    def test_prequeue_callback_closes_exact_lease_before_spawn(self):
        event = self.event(1)
        def close(record):
            if record.lifecycle == journal.LAUNCHING:
                self.callback = None
                notice = self.journal.update_source_wake(SOURCE, "status")["notice"]["notice_id"]
                self.journal.update_source_wake(SOURCE, "consume_notice", notice)
                self.journal.update_source_wake(SOURCE, "list_pending")
                self.journal.update_source_wake(SOURCE, "source_terminal", "callback-terminal")
        self.callback = close
        self.assertEqual(self.engine.process_event(event), "pickup_ready")
        self.assertEqual(self.calls, [])
        self.assertEqual(self.record(event).terminal_evidence, "monitor_pickup_ready")
        self.assertTrue(self.snapshot()["notices"][-1]["closed"])


if __name__ == "__main__":
    unittest.main()
