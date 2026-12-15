"""Production dispatcher boundary, isolated journal and counted queue calls."""
from concurrent.futures import ThreadPoolExecutor
import unittest
from unittest import mock
import test_coalesced_dispatcher as fixtures


class NoSpawnRecoveryTests(unittest.TestCase):
    setUp = fixtures.CoalescedDispatcherTests.setUp
    accepted = fixtures.CoalescedDispatcherTests.accepted
    event = fixtures.CoalescedDispatcherTests.event
    terminal = fixtures.CoalescedDispatcherTests.terminal
    record = fixtures.CoalescedDispatcherTests.record
    snapshot = fixtures.CoalescedDispatcherTests.snapshot

    def fail_once(self):
        self.attempts = []
        def fail(*args):
            self.attempts.append(args)
            return fixtures.desktop_queue.QueueEvidence(error_class="spawn_failed", spawned=False)
        self.runner = fail
        self.engine.process_event(self.event(701))
        return fail

    def test_two_no_spawns_then_reload_and_concurrent_terminals_never_third_attempt(self):
        self.fail_once()
        self.engine.process_event(self.terminal(971))
        self.assertEqual(len(self.attempts), 2)
        # Load serialization exactly as another process would; preserve the
        # original ReturnJournal object so source lock and binding owner match.
        source = self.journal._get_journal(fixtures.journal._source_key(fixtures.SOURCE))
        source.source_wake = fixtures.journal.SourceWakeState.from_json(source.source_wake.to_json())
        with ThreadPoolExecutor(max_workers=4) as pool:
            list(pool.map(self.engine.process_event, [self.terminal(n) for n in range(972,980)]))
        self.assertEqual(len(self.attempts), 2)
        self.assertTrue(self.snapshot()["notices"][-1]["retry_attempted"])

    def test_changed_binding_and_manual_pickup_preserve_zero_retry(self):
        self.fail_once()
        self.providers.generations.clear()
        self.engine.process_event(self.terminal(980))
        self.assertEqual(len(self.attempts), 1)

    def test_consumed_manual_pickup_prevents_retry(self):
        self.fail_once()
        self.journal.update_source_wake(fixtures.SOURCE, "open_manual_pickup")
        self.engine.process_event(self.terminal(981))
        self.assertEqual(len(self.attempts), 1)

    def test_failed_retry_wal_never_calls_queue(self):
        self.fail_once()
        source = self.journal._get_journal(fixtures.journal._source_key(fixtures.SOURCE))
        with mock.patch.object(type(source), "_persist", side_effect=OSError("disk failed")):
            with self.assertRaises(OSError):
                self.engine.process_event(self.terminal(982))
        self.assertEqual(len(self.attempts), 1)
        self.assertFalse(self.snapshot()["notices"][-1]["retry_attempted"])

    def test_compatibility_rollback_default_disables_saved_retry_flag(self):
        self.fail_once()
        source = self.journal._get_journal(fixtures.journal._source_key(fixtures.SOURCE))
        state = fixtures.journal.SourceWakeState.from_json(source.source_wake.to_json())
        self.assertIsNone(state.source_terminal(fixtures.SOURCE, "old-dispatcher")["plan"])
        self.assertFalse(state.to_dict()["notices"][-1]["retry_attempted"])

    def test_queued_uncertain_legacy_and_invalid_flags_never_authorize_retry(self):
        self.fail_once()
        original = self.snapshot()
        for queue_state in ("queued", "uncertain", "retained_manual"):
            state_data = self.snapshot()
            notice = state_data["notices"][-1]
            notice["queue_state"] = queue_state
            if queue_state == "retained_manual":
                notice.pop("retryable_no_spawn")
                notice.pop("retry_attempted")
            state = fixtures.journal.SourceWakeState.from_dict(state_data)
            self.assertIsNone(state.source_terminal(fixtures.SOURCE, queue_state,
                                                   allow_no_spawn_retry=True)["plan"])
        original["notices"][-1]["retry_attempted"] = "false"
        with self.assertRaises(ValueError):
            fixtures.journal.SourceWakeState.from_dict(original)


if __name__ == "__main__":
    unittest.main()
