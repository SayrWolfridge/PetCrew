import json
import sqlite3
import unittest

import test_coalesced_dispatcher as fixtures
from desktop_notice_witness import WITNESS_MARKER, finished_notice_visible


class DesktopWitnessTests(unittest.TestCase):
    def setUp(self):
        self.fixture = fixtures.CoalescedDispatcherTests()
        self.fixture.setUp()
        self.addCleanup(self.fixture.doCleanups)
        self.home = self.fixture.root / ".codex"
        sessions = self.home / "sessions"
        sessions.mkdir(parents=True)
        self.rollout = sessions / "fixture.jsonl"
        with sqlite3.connect(self.home / "state_5.sqlite") as db:
            db.execute("CREATE TABLE threads(id TEXT, rollout_path TEXT, archived INTEGER)")
            db.execute("INSERT INTO threads VALUES (?, ?, 0)", (fixtures.SOURCE, str(self.rollout)))
        self.fixture.engine._delivery_witness = (
            lambda source, text: finished_notice_visible(self.home, source, text)
        )

    def history(self, text, *, role="user", terminal="task_complete", terminal_turn="turn-one"):
        rows = [
            {"type": "session_meta", "payload": {"id": fixtures.SOURCE}},
            {"type": "event_msg", "payload": {"type": "task_started", "turn_id": "turn-one"}},
            {"type": "response_item", "payload": {"type": "message", "role": role,
             "content": [{"type": "input_text", "text": text}]}},
        ]
        if terminal is not None:
            rows.append({"type": "event_msg", "payload": {"type": terminal, "turn_id": terminal_turn}})
        self.rollout.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")

    def test_confirmed_input_after_restart_releases_slot_and_sends_only_new_result(self):
        f = self.fixture
        first, fresh = f.event(10), f.event(11)
        self.assertEqual(f.engine.process_event(first), "queued")
        old = f.snapshot()
        text = f.calls[0][2]
        self.assertTrue(text.endswith(WITNESS_MARKER))
        self.history(text)
        f.journal = fixtures.journal.ReturnJournal()
        f.engine._journal = f.journal
        self.assertEqual(f.engine.process_event(fresh), "queued")
        self.assertNotEqual(f.engine.process_event(fresh), "queued")
        self.assertEqual(len(f.calls), 2)
        new = f.snapshot()
        closed, queued = new["notices"]
        self.assertEqual(closed, dict(old["notices"][0], closed=True, delivery_observed=True))
        self.assertEqual(new["receipts"][0], old["receipts"][0])
        self.assertEqual(len(queued["receipts"]), 1)
        self.assertIn(fresh["completion_id"], queued["receipts"][0])

    def test_long_queued_notice_is_recognized_once_after_upgrade(self):
        f = self.fixture
        first, fresh = f.event(10), f.event(11)
        original = f.engine._source_notice_prompt
        f.engine._source_notice_prompt = f.engine._legacy_source_notice_prompt
        self.assertEqual(f.engine.process_event(first), "queued")
        text = f.calls[0][2]
        self.assertGreater(len(text), 1000)
        self.history(text)
        f.engine._source_notice_prompt = original
        f.journal = fixtures.journal.ReturnJournal()
        f.engine._journal = f.journal
        self.assertEqual(f.engine.process_event(fresh), "queued")
        self.assertNotEqual(f.engine.process_event(fresh), "queued")
        self.assertEqual(len(f.calls), 2)
        self.assertLess(len(f.calls[1][2]), 280)
        self.assertTrue(f.snapshot()["notices"][0]["delivery_observed"])

    def test_uncertain_or_legacy_appearance_keeps_original_slot(self):
        f = self.fixture
        self.assertEqual(f.engine.process_event(f.event(20)), "queued")
        text = f.calls[0][2]
        for content, options in (
            (text.removesuffix(WITNESS_MARKER), {}),
            (text + " different", {}),
            (text, {"role": "assistant"}),
            (text, {"terminal": None}),
            (text, {"terminal": "turn_aborted"}),
            (text, {"terminal_turn": "foreign-turn"}),
        ):
            self.history(content, **options)
            self.assertFalse(finished_notice_visible(self.home, fixtures.SOURCE, text))
        self.history(text)
        self.assertFalse(finished_notice_visible(self.home, fixtures.OTHER, text))
        self.history(text.removesuffix(WITNESS_MARKER))
        self.assertNotEqual(f.engine.process_event(f.event(21)), "queued")
        self.assertEqual(len(f.calls), 1)
        self.assertFalse(f.snapshot()["notices"][0]["closed"])

    def test_source_terminal_releases_result_received_during_the_original_turn(self):
        f = self.fixture
        self.assertEqual(f.engine.process_event(f.event(30)), "queued")
        text = f.calls[0][2]
        self.history(text, terminal=None)
        fresh = f.event(31)
        self.assertEqual(f.engine.process_event(fresh), "pickup_ready")
        self.assertEqual(len(f.calls), 1)
        self.history(text)
        terminal = f.terminal()
        f.engine.process_event(terminal)
        f.engine.process_event(terminal)
        self.assertEqual(len(f.calls), 2)
        self.assertIn(fresh["completion_id"], f.snapshot()["notices"][-1]["receipts"][0])


if __name__ == "__main__":
    unittest.main()
