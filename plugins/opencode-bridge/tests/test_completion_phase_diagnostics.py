import hashlib
import importlib.util
import json
import sys
import threading
from types import SimpleNamespace
import unittest
from pathlib import Path
from unittest import mock


SCRIPT = Path(__file__).parents[1] / "scripts" / "opencode_relay.py"
sys.path.insert(0, str(SCRIPT.parent))
SPEC = importlib.util.spec_from_file_location("opencode_relay_phase_diagnostics", SCRIPT)
assert SPEC and SPEC.loader
relay = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = relay
SPEC.loader.exec_module(relay)


def receipt(cursor: int, *, provider: str = "opencode", completion_id: str | None = None) -> dict:
    return {
        "cursor": cursor,
        "provider": provider,
        "completion_id": completion_id or f"completion:{cursor:064x}",
        "phase": "completed",
    }


class CompletionPhaseDiagnosticsTests(unittest.TestCase):
    def test_correlates_phases_and_measures_queued_delay(self):
        entered = threading.Event()
        release = threading.Event()
        events = []
        clock_values = iter([0.0, 0.0, 1.0, 2.0, 10.0, 15.0])

        def handler(record):
            if record["cursor"] == 1:
                entered.set()
                self.assertTrue(release.wait(2))
            return "waiting"

        with mock.patch.object(relay, "time", SimpleNamespace(monotonic=lambda: next(clock_values))), \
                mock.patch.object(relay, "_append_log", side_effect=lambda event, **fields: events.append((event, fields))):
            dispatcher = relay._CompletionDispatcher(handler=handler, cursor_writer=lambda _cursor: None, max_workers=1)
            try:
                dispatcher.submit(receipt(1))
                self.assertTrue(entered.wait(2))
                dispatcher.submit(receipt(2))
                release.set()
            finally:
                release.set()
                dispatcher.close()

        second = [fields for event, fields in events if fields.get("cursor") == 2]
        self.assertEqual([event for event, fields in events if fields.get("cursor") == 2], [
            "completion_received", "completion_worker_started", "completion_worker_finished"
        ])
        self.assertEqual(second[1]["queue_delay_ms"], 9000)
        self.assertEqual(second[2]["elapsed_ms"], 5000)
        self.assertFalse(second[1]["queue_delay_capped"])
        self.assertFalse(second[2]["elapsed_capped"])
        self.assertEqual(second[0]["provider"], "opencode")
        self.assertEqual(second[0]["completion_digest"], hashlib.sha256(receipt(2)["completion_id"].encode("ascii")).hexdigest())
        self.assertLess(max(len(json.dumps({"event": event, **fields})) for event, fields in events), 1024)

    def test_duration_caps_are_independent_and_deterministic(self):
        entered = threading.Event()
        release = threading.Event()
        events = []
        clock_values = iter([0.0, 0.0, 1.0, 2.0, 602.0, 1203.0])

        def handler(record):
            if record["cursor"] == 1:
                entered.set()
                self.assertTrue(release.wait(2))
            return "waiting"

        with mock.patch.object(relay, "time", SimpleNamespace(monotonic=lambda: next(clock_values))), \
                mock.patch.object(relay, "_append_log", side_effect=lambda event, **fields: events.append((event, fields))):
            dispatcher = relay._CompletionDispatcher(handler=handler, cursor_writer=lambda _cursor: None, max_workers=1)
            try:
                dispatcher.submit(receipt(1))
                self.assertTrue(entered.wait(2))
                dispatcher.submit(receipt(2))
                release.set()
            finally:
                release.set()
                dispatcher.close()

        second = [fields for event, fields in events if fields.get("cursor") == 2]
        self.assertEqual(second[1]["queue_delay_ms"], 600000)
        self.assertTrue(second[1]["queue_delay_capped"])
        self.assertEqual(second[2]["elapsed_ms"], 600000)
        self.assertTrue(second[2]["elapsed_capped"])

    def test_runtime_reason_is_allowlisted_and_exception_text_is_omitted(self):
        events = []

        def handler(_record):
            raise RuntimeError("journal_unreadable")

        with mock.patch.object(relay, "_append_log", side_effect=lambda event, **fields: events.append((event, fields))):
            dispatcher = relay._CompletionDispatcher(handler=handler, cursor_writer=lambda _cursor: None)
            dispatcher.submit(receipt(3))
            dispatcher.close()
        finished = next(fields for event, fields in events if event == "completion_worker_finished")
        self.assertEqual(finished["reason"], "journal_unreadable")
        self.assertEqual(finished["error_class"], "RuntimeError")

    def test_exception_event_name_is_preserved_and_class_name_is_sanitized(self):
        events = []
        unsafe_type = type("PRIVATE PATH / PROMPT", (RuntimeError,), {})

        def handler(_record):
            raise unsafe_type("private exception text")

        with mock.patch.object(relay, "_append_log", side_effect=lambda event, **fields: events.append((event, fields))):
            dispatcher = relay._CompletionDispatcher(handler=handler, cursor_writer=lambda _cursor: None)
            dispatcher.submit(receipt(8))
            dispatcher.close()
        legacy = next(fields for event, fields in events if event == "completion_handler_exception")
        finished = next(fields for event, fields in events if event == "completion_worker_finished")
        self.assertEqual(legacy["error"], "other")
        self.assertEqual(finished["error_class"], "other")
        self.assertNotIn("PRIVATE PATH", json.dumps(events))
        self.assertNotIn("private exception text", json.dumps(events))

    def test_malicious_identity_and_exception_payload_are_not_persisted(self):
        secret = "PROMPT_SECRET / C:\\private\\transcript"
        events = []

        def handler(_record):
            raise RuntimeError(secret)

        malicious = receipt(4, completion_id=secret)
        malicious["provider"] = secret
        with mock.patch.object(relay, "_append_log", side_effect=lambda event, **fields: events.append((event, fields))):
            dispatcher = relay._CompletionDispatcher(handler=handler, cursor_writer=lambda _cursor: None)
            dispatcher.submit(receipt(4))
            dispatcher.submit(malicious)
            dispatcher.close()
        serialized = json.dumps(events)
        self.assertNotIn(secret, serialized)
        valid_finished = next(fields for event, fields in events
                              if event == "completion_worker_finished" and fields.get("cursor") == 4)
        self.assertNotIn("reason", valid_finished)
        self.assertEqual(sum(event == "completion_received" for event, _fields in events), 1)

    def test_log_failures_do_not_block_handler_or_cursor_bookkeeping(self):
        handled = []
        cursors = []

        def handler(record):
            handled.append(record["cursor"])
            return "waiting"

        with mock.patch.object(relay, "_append_log", side_effect=OSError("log unavailable")):
            dispatcher = relay._CompletionDispatcher(handler=handler, cursor_writer=cursors.append, max_workers=1)
            dispatcher.submit(receipt(5))
            dispatcher.close()
        self.assertEqual(handled, [5])
        self.assertEqual(cursors, [5])

    def test_logging_failure_preserves_retry_cursor_block_and_single_handler_calls(self):
        handled = []
        cursors = []

        def handler(record):
            handled.append(record["cursor"])
            if record["cursor"] == 5:
                raise RuntimeError("journal_unreadable")
            return "waiting"

        with mock.patch.object(relay, "_append_log", side_effect=OSError("log unavailable")):
            dispatcher = relay._CompletionDispatcher(handler=handler, cursor_writer=cursors.append)
            dispatcher.submit(receipt(5))
            dispatcher.submit(receipt(6))
            dispatcher.close()
        self.assertEqual(handled, [5, 6])
        self.assertEqual(cursors, [])
        self.assertEqual(dispatcher._pending, [])
        self.assertTrue(dispatcher._cursor_blocked)

    def test_all_existing_process_outcomes_are_preserved_and_arbitrary_value_is_generic(self):
        outcomes = ["invalid", "unrouted", "stale", "pickup_ready", "queued", "resumed",
                    "failed", "waiting", "none", "SECRET_RESULT"]
        returned = iter(outcomes)
        events = []
        with mock.patch.object(relay, "_append_log", side_effect=lambda event, **fields: events.append((event, fields))):
            dispatcher = relay._CompletionDispatcher(handler=lambda _record: next(returned),
                                                     cursor_writer=lambda _cursor: None, max_workers=1)
            for cursor in range(20, 30):
                dispatcher.submit(receipt(cursor))
            dispatcher.close()
        results = [fields["result"] for event, fields in events if event == "completion_worker_finished"]
        self.assertEqual(results, outcomes[:-1] + ["other"])
        self.assertNotIn("SECRET_RESULT", json.dumps(events))

    def test_concurrent_receipts_keep_distinct_correlation(self):
        events = []
        barrier = threading.Barrier(2)

        def handler(record):
            barrier.wait(2)
            return "resumed"

        with mock.patch.object(relay, "_append_log", side_effect=lambda event, **fields: events.append((event, fields))):
            dispatcher = relay._CompletionDispatcher(handler=handler, cursor_writer=lambda _cursor: None, max_workers=2)
            dispatcher.submit(receipt(6))
            dispatcher.submit(receipt(7, provider="codex"))
            dispatcher.close()
        finished = [fields for event, fields in events if event == "completion_worker_finished"]
        self.assertEqual({fields["cursor"] for fields in finished}, {6, 7})
        self.assertEqual({fields["provider"] for fields in finished}, {"opencode", "codex"})
        self.assertEqual(len({fields["completion_digest"] for fields in finished}), 2)

    def test_oversized_cursor_omits_diagnostic_identity(self):
        events = []
        with mock.patch.object(relay, "_append_log", side_effect=lambda event, **fields: events.append((event, fields))):
            dispatcher = relay._CompletionDispatcher(handler=lambda _record: "waiting",
                                                     cursor_writer=lambda _cursor: None)
            dispatcher.submit(receipt(2**63))
            dispatcher.close()
        self.assertEqual(events, [])


if __name__ == "__main__":
    unittest.main()
