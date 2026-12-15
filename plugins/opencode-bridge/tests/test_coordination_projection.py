from __future__ import annotations

from contextlib import nullcontext
from datetime import datetime, timezone
import hashlib
import os
from pathlib import Path
import sys
import tempfile
import unittest
import uuid
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))
import desktop_queue
import relay_providers
import return_journal as journal


SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
TARGET = "01a00000-0000-7000-8000-bde56cf77467"


class Providers:
    def __init__(self):
        self.routes = {}
        self.generations = {}
        self.attempted = set()
        self.delivered = set()

    def lookup_event(self, event):
        return self.routes.get(event.get("completion_id"))

    def validate(self, record):
        return (self.generations.get(record.session_id) == record.binding_generation
                and record.completion_id in self.routes)

    def claim(self, record):
        if not self.validate(record):
            return False
        self.attempted.add(record.completion_id)
        return True

    def complete(self, record):
        if not self.validate(record):
            return False
        self.delivered.add(record.completion_id)
        return True

    def prompt(self, record):
        return f"receipt {record.completion_id}"

    def source_matches_event(self, source, event):
        return relay_providers.source_matches_event(source, event)


class CoordinationProjectionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        patch = mock.patch.dict(os.environ, LOCALAPPDATA=self.temp.name)
        patch.start()
        self.addCleanup(patch.stop)
        self.journal = journal.ReturnJournal()
        self.providers = Providers()
        self.calls = []
        self.queue_mode = "accepted"

        def queue_runner(executable, source, prompt, workspace):
            self.calls.append((source, prompt))
            if self.queue_mode == "uncertain":
                return desktop_queue.QueueEvidence(
                    error_class="timeout", spawned=True
                )
            queue_id = str(uuid.UUID(int=0x1A107F4A99870001 + len(self.calls)))
            return desktop_queue.QueueEvidence(
                accepted=True, queue_message_id=queue_id, exit_code=0, spawned=True
            )

        self.dispatcher = journal.ReturnDispatcher(
            self.journal,
            providers=self.providers,
            queue_config=lambda _source: Path(self.temp.name) / "codex.exe",
            queue_runner=queue_runner,
            publisher=lambda _event: (202, ""),
            monitor_pickup_providers={"codex", "opencode"},
            status_probe=mock.Mock(side_effect=AssertionError("no status probe")),
            runner=mock.Mock(side_effect=AssertionError("no headless writer")),
            coalesced_queue=True,
        )

    def return_event(self, number, provider="opencode"):
        completion = "completion:" + format(number, "064x")
        session = "session:" + hashlib.sha256(f"{provider}-{number}".encode()).hexdigest()
        generation = f"generation-{number}"
        self.providers.generations[session] = generation
        route = dict(
            provider=provider,
            source_task_id=SOURCE,
            completion_id=completion,
            binding_generation=generation,
            cursor=number,
            terminal_phase="completed",
            workspace=self.temp.name,
            session_id=session,
            opencode_session_id=f"ses_{number}" if provider == "opencode" else "",
            codex_thread_id=SOURCE if provider == "opencode" else TARGET,
            agent_id="turn:" + "f" * 64,
            completed_at=datetime.now(timezone.utc).isoformat(),
        )
        self.providers.routes[completion] = route
        return dict(
            provider=provider,
            completion_id=completion,
            cursor=number,
            session_id=session,
            phase="completed",
            agent_id="turn:" + "f" * 64,
            completed_at=datetime.now(timezone.utc).isoformat(),
        )

    def source_terminal(self, number):
        return dict(
            provider="codex",
            session_id="session:" + hashlib.sha256(SOURCE.encode()).hexdigest(),
            cursor=number,
            phase="completed",
            completion_id="completion:" + format(number, "064x"),
            agent_id="turn:" + "a" * 64,
            completed_at=datetime.now(timezone.utc).isoformat(),
        )

    def record(self, completion_id):
        return next(r for r in self.journal.all_records()
                    if r.completion_id == completion_id)

    def test_closed_enum_projection_and_structured_event_are_bounded(self):
        cases = [
            (journal.LAUNCHING, None, None, None, "working", "headless"),
            (journal.RUNNING, None, None, "desktop_queue", "working", "desktop_queue"),
            (journal.FINISHED, "desktop_queue_accepted", None, "desktop_queue",
             "return_pending", "desktop_queue"),
            (journal.FINISHED, "monitor_pickup_ready", None, None, "manual_pickup", "manual"),
            (journal.WAITING, None, "unstarted_busy", None, "manual_pickup", "manual"),
            (journal.UNCERTAIN, None, None, "desktop_queue", "delivery_uncertain", "desktop_queue"),
            (journal.FAILED, None, None, None, "delivery_uncertain", "unknown"),
            (journal.RECEIVED, None, None, None, "retry_waiting", "unknown"),
            (journal.WAITING, None, None, None, "retry_waiting", "unknown"),
            (journal.FINISHED, "source_pickup_accepted", None, "manual", "accepted", "manual"),
            (journal.FINISHED, "completed", None, None, "return_pending", "unknown"),
        ]
        record = journal.ReturnRecord("opencode", SOURCE, "completion:" + "a" * 64,
                                      "generation", opencode_session_id="ses_example")
        for lifecycle, evidence, error, delivery, expected_state, expected_transport in cases:
            with self.subTest(lifecycle=lifecycle, evidence=evidence, error=error):
                record.lifecycle = lifecycle
                record.terminal_evidence = evidence
                record.error_class = error
                record.delivery_transport = delivery
                coordination = journal.coordination_for_return(record)
                self.assertEqual(coordination, {
                    "state": expected_state,
                    "transport": expected_transport,
                })
                self.assertIn(coordination["state"], journal.COORDINATION_STATES)
                self.assertIn(coordination["transport"], journal.COORDINATION_TRANSPORTS)

        record.lifecycle = journal.FINISHED
        record.terminal_evidence = "desktop_queue_accepted"
        record.delivery_transport = "desktop_queue"
        event = journal._build_status_event(record.source_key, record)
        payload_coordination = event["payload"]["coordination"]
        self.assertEqual(set(payload_coordination), {"state", "transport"})
        self.assertEqual(payload_coordination["state"], "return_pending")
        self.assertEqual(event["payload"]["result"]["unread"], True)
        serialized = str(payload_coordination)
        for sensitive in ("prompt", "transcript", "credential", "command"):
            self.assertNotIn(sensitive, serialized)

    def test_queue_accepted_receipt_stays_pending_until_exact_source_acceptance(self):
        event = self.return_event(1)
        self.assertEqual(self.dispatcher.process_event(event), "queued")
        record = self.record(event["completion_id"])
        status = journal._build_status_event(record.source_key, record)
        self.assertEqual(status["payload"]["coordination"], {
            "state": "return_pending", "transport": "desktop_queue",
        })
        self.assertTrue(status["payload"]["result"]["unread"])
        self.assertEqual(self.journal.update_source_wake(SOURCE, "status")["pending_count"], 1)

        notice = self.journal.update_source_wake(SOURCE, "status")["notice"]
        self.journal.update_source_wake(SOURCE, "consume_notice", notice["notice_id"])
        self.journal.update_source_wake(SOURCE, "list_pending")
        accepted = self.journal.accept_pickup_receipt(
            SOURCE,
            record.job_id,
            binding_lock=lambda _record: nullcontext(),
            validate=self.providers.validate,
        )
        self.assertTrue(accepted["accepted"])
        refreshed = journal._build_status_event(record.source_key, record)
        self.assertEqual(refreshed["payload"]["coordination"], {
            "state": "accepted", "transport": "desktop_queue",
        })
        self.assertFalse(refreshed["payload"]["result"]["unread"])
        self.assertEqual(self.journal.update_source_wake(SOURCE, "status")["pending_count"], 0)

    def test_exact_source_terminal_advances_eligible_delta_once(self):
        first = self.return_event(1)
        self.assertEqual(self.dispatcher.process_event(first), "queued")
        first_notice = self.journal.update_source_wake(SOURCE, "status")["notice"]
        self.journal.update_source_wake(SOURCE, "consume_notice", first_notice["notice_id"])

        later = self.return_event(2)
        self.assertEqual(self.dispatcher.process_event(later), "pickup_ready")
        self.assertEqual(len(self.calls), 1)
        terminal = self.source_terminal(901)
        self.assertTrue(self.providers.source_matches_event(SOURCE, terminal))
        self.assertEqual(self.dispatcher.process_event(terminal), "unrouted")
        self.assertEqual(len(self.calls), 2)
        second_notice = self.journal.update_source_wake(SOURCE, "status")["notice"]
        self.assertNotEqual(second_notice["notice_id"], first_notice["notice_id"])
        self.assertEqual(second_notice["queue_state"], "queued")
        self.assertEqual(self.dispatcher.process_event(terminal), "unrouted")
        self.assertEqual(len(self.calls), 2)

    def test_uncertain_notice_is_retained_and_source_terminal_never_replays_it(self):
        self.queue_mode = "uncertain"
        event = self.return_event(1)
        self.assertEqual(self.dispatcher.process_event(event), "failed")
        self.assertEqual(len(self.calls), 1)
        notice = self.journal.update_source_wake(SOURCE, "status")["notice"]
        self.assertEqual(notice["queue_state"], "uncertain")
        self.assertEqual(self.dispatcher.process_event(self.source_terminal(902)), "unrouted")
        self.assertEqual(len(self.calls), 1)
        current = self.journal.update_source_wake(SOURCE, "status")["notice"]
        self.assertEqual(current["queue_state"], "uncertain")


if __name__ == "__main__":
    unittest.main()
