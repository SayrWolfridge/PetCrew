from __future__ import annotations

import json
import sqlite3
import sys
import tempfile
import unittest
from contextlib import closing
from pathlib import Path
from unittest import mock

SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
from mika_mirror import MirrorEngine
from mika_source_intake import MikaSourceIntake
from test_mika_mirror import CARD, OTHER_CARD, ISSUE, PROJECT, SOURCE_PROJECT, SESSION, FakeSource, FakeSink, make_card


def event(**overrides):
    value = {"kind": "stage_projection", "card_id": CARD,
             "project": SOURCE_PROJECT, "source_revision": "rev-0001"}
    value.update(overrides)
    return value


class IntakeFixture:
    def __init__(self, root):
        self.path = Path(root) / "intake.sqlite"
        self.source = FakeSource({CARD: make_card(stage="working")})
        self.sink = FakeSink()
        self.config = {"project": PROJECT, "source_project": SOURCE_PROJECT,
                       "cards": {CARD: ISSUE}, "sessions": {SESSION: CARD}}
        self.engine = MirrorEngine(state_path=self.path, config=self.config,
                                   source_loader=self.source, sink=self.sink)
        self.intake = MikaSourceIntake(self.engine, enabled=True,
                                      callbacks_deadline_guaranteed=True)

    def rows(self):
        with closing(sqlite3.connect(self.path)) as connection:
            connection.row_factory = sqlite3.Row
            return [dict(row) for row in connection.execute("SELECT * FROM projections")]


class MikaSourceIntakeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.f = IntakeFixture(self.temp.name)

    def test_disabled_admission_has_zero_callback_or_new_state_effects(self):
        for intake in (MikaSourceIntake(), MikaSourceIntake(self.f.engine),
                       MikaSourceIntake(self.f.engine, enabled=True),
                       MikaSourceIntake(self.f.engine, enabled=1, callbacks_deadline_guaranteed=True)):
            self.assertEqual(intake.accept(event())["reason"], "intake_disabled")
            intake.after_response({"status": "accepted", "state": "pending"})
        self.assertEqual(self.f.rows(), [])
        self.assertEqual(self.f.source.calls, [])
        self.assertEqual(self.f.sink.apply_calls, [])

    def test_strict_keys_and_identifier_values_fail_before_callbacks(self):
        for payload in ([], {**event(), "prompt": "SECRET_SENTINEL"}, event(project=None),
                        event(card_id="x" * 201), event(source_revision="has space"),
                        event(kind="unknown"), {k: v for k, v in event().items() if k != "project"}):
            self.assertEqual(self.f.intake.accept(payload)["status"], "rejected")
        self.assertEqual(self.f.rows(), [])
        self.assertEqual(self.f.source.calls, [])

    def test_accept_is_committed_and_delivery_explicit(self):
        receipt = self.f.intake.accept(event())
        self.assertEqual(receipt["status"], "accepted")
        self.assertEqual(self.f.rows()[0]["state"], "pending")
        self.assertEqual(self.f.sink.apply_calls, [])
        self.f.intake.after_response(receipt)
        self.assertEqual(len(self.f.sink.apply_calls), 1)
        self.assertEqual(self.f.rows()[0]["state"], "acked")
        self.assertEqual((self.f.sink.model_runs, self.f.sink.assignments), (0, 0))

    def test_duplicate_restart_has_one_apply(self):
        first = self.f.intake.accept(event())
        self.f.intake.after_response(first)
        restarted = MirrorEngine(state_path=self.f.path, config=self.f.config,
                                 source_loader=self.f.source, sink=self.f.sink)
        intake = MikaSourceIntake(restarted, enabled=True, callbacks_deadline_guaranteed=True)
        duplicate = intake.accept(event())
        self.assertEqual(duplicate["status"], "duplicate")
        self.assertEqual(duplicate["state"], "acked")
        intake.after_response(duplicate)
        self.assertEqual(len(self.f.sink.apply_calls), 1)
        self.assertEqual(len(self.f.rows()), 1)

    def test_delivery_uses_one_event_batch_and_filters_ineligible_receipts(self):
        receipt = self.f.intake.accept(event())
        with mock.patch.object(self.f.engine, "deliver_batch") as batch:
            self.f.intake.after_response(receipt)
            batch.assert_called_once_with("event", limit=1, dedupe_key=receipt["dedupe_key"])
            for state in ("delivery_uncertain", "acked", "conflict", "unsupported", "superseded"):
                self.f.intake.after_response({**receipt, "state": state})
            self.f.intake.after_response({**receipt, "status": "rejected"})
            self.assertEqual(batch.call_count, 1)

    def test_stale_foreign_and_unknown_source_have_zero_rows_or_sink_calls(self):
        for payload, reason in ((event(source_revision="rev-old"), "stale"),
                                (event(project="foreign"), "foreign_project"),
                                (event(card_id="unmapped"), "absent_route")):
            result = self.f.intake.accept(payload)
            self.assertEqual(result["reason"], reason)
            self.f.intake.after_response(result)
        self.f.source.cards[CARD] = make_card(project="foreign")
        self.assertEqual(self.f.intake.accept(event())["reason"], "foreign_project")
        self.f.source.cards.clear()
        self.assertEqual(self.f.intake.accept(event())["reason"], "unknown_card")
        self.assertEqual(self.f.rows(), [])
        self.assertEqual(self.f.sink.read_calls, 0)

    def test_loader_error_is_safe_and_recoverable(self):
        self.f.source.failure = TimeoutError("SECRET_PROMPT_SENTINEL")
        result = self.f.intake.accept(event())
        self.assertEqual(result["reason"], "source_unavailable")
        self.assertNotIn("SECRET", json.dumps(result))
        self.assertEqual(self.f.rows(), [])
        self.f.source.failure = None
        self.assertEqual(self.f.intake.accept(event())["status"], "accepted")

    def test_offline_then_current_revision_reconnect(self):
        self.f.sink.available = False
        receipt = self.f.intake.accept(event())
        self.f.intake.after_response(receipt)
        self.assertEqual(self.f.rows()[0]["state"], "pending_offline")
        self.f.source.cards[CARD] = make_card(stage="waiting", revision="rev-0002")
        self.f.sink.available = True
        report = self.f.engine.deliver_batch("reconnect", limit=1)
        self.assertEqual(report["superseded"], 1)
        self.assertEqual(self.f.sink.apply_calls, [])
        new = self.f.intake.accept(event(source_revision="rev-0002"))
        self.f.intake.after_response(new)
        self.assertEqual(len(self.f.sink.apply_calls), 1)
        self.assertEqual(self.f.sink.managed["status"], "blocked")

    def test_uncertain_delivery_duplicate_requires_exact_lookup(self):
        self.f.sink.apply_mode = "write_then_raise"
        receipt = self.f.intake.accept(event())
        self.f.intake.after_response(receipt)
        self.assertEqual(self.f.rows()[0]["state"], "delivery_uncertain")
        self.f.intake.after_response(self.f.intake.accept(event()))
        self.assertEqual(len(self.f.sink.apply_calls), 1)
        self.assertEqual(self.f.engine.resolve_uncertain(receipt["dedupe_key"])["status"], "acked")
        self.assertEqual(len(self.f.sink.apply_calls), 1)

    def test_sink_timeout_retains_safe_intent(self):
        self.f.sink.apply_mode = "raise"
        receipt = self.f.intake.accept(event())
        self.f.intake.after_response(receipt)
        row = self.f.rows()[0]
        self.assertEqual(row["state"], "delivery_uncertain")
        self.assertEqual(row["attempts"], 1)
        self.assertEqual(row["error_type"], "TimeoutError")

    def test_intake_and_delivery_exceptions_have_fixed_safe_result(self):
        with mock.patch.object(self.f.engine, "accept", side_effect=RuntimeError("SECRET")):
            self.assertEqual(self.f.intake.accept(event()), {
                "status": "unavailable", "reason": "intake_unavailable", "dedupe_key": "", "state": ""})
        receipt = self.f.intake.accept(event())
        with mock.patch.object(self.f.engine, "deliver_batch", side_effect=RuntimeError("SECRET")):
            self.f.intake.after_response(receipt)
        self.assertEqual(self.f.rows()[0]["state"], "pending")

    def test_request_privacy_sentinels_excluded_from_database_and_receipt(self):
        marker = "SECRET_PROMPT_TRANSCRIPT_SENTINEL"
        for key in ("prompt", "transcript", "command", "environment", "credential"):
            result = self.f.intake.accept({**event(), key: marker})
            self.assertEqual(result["reason"], "unknown_keys")
            self.assertNotIn(marker, json.dumps(result))
        self.f.source.cards[CARD]["prompt"] = marker
        receipt = self.f.intake.accept(event())
        self.assertNotIn(marker, json.dumps(receipt))
        self.assertNotIn(marker.encode(), self.f.path.read_bytes())

    def test_technical_identity_preserves_working_task_authority(self):
        payload = {"kind": "technical_activity", "card_id": CARD, "project": SOURCE_PROJECT,
                   "binding_generation": "generation-1", "completion_id": "completion-1",
                   "phase": "completed", "session_id": SESSION}
        receipt = self.f.intake.accept(payload)
        self.f.intake.after_response(receipt)
        self.assertEqual(self.f.sink.apply_calls[0]["managed"], {"technical_phase": "completed"})

    def test_delivery_freshness_load_failure_has_zero_sink_calls(self):
        receipt = self.f.intake.accept(event())
        self.f.source.failure = TimeoutError("SECRET")
        self.f.intake.after_response(receipt)
        row = self.f.rows()[0]
        self.assertEqual(row["state"], "pending")
        self.assertEqual(row["error_class"], "source_unavailable")
        self.assertEqual(self.f.sink.read_calls, 0)

    def test_current_event_targets_its_receipt_amid_older_offline_revision(self):
        self.f.sink.available = False
        old = self.f.intake.accept(event())
        self.f.intake.after_response(old)
        before = self.f.rows()[0]
        self.assertEqual(before["state"], "pending_offline")
        self.f.source.cards[CARD] = make_card(stage="waiting", revision="rev-0002")
        self.f.sink.available = True
        current = self.f.intake.accept(event(source_revision="rev-0002"))
        self.f.intake.after_response(current)
        rows = {row["dedupe_key"]: row for row in self.f.rows()}
        self.assertEqual(rows[old["dedupe_key"]], before)
        self.assertEqual(rows[current["dedupe_key"]]["state"], "acked")
        self.assertEqual(rows[current["dedupe_key"]]["attempts"], 1)
        self.assertEqual(len(self.f.sink.apply_calls), 1)
        self.assertEqual(self.f.sink.managed["status"], "blocked")
        report = self.f.engine.deliver_batch("reconnect", limit=1)
        self.assertEqual(report["superseded"], 1)
        self.assertEqual(len(self.f.sink.apply_calls), 1)

    def test_current_event_leaves_earlier_other_card_pending_intact(self):
        self.f.source.cards[OTHER_CARD] = make_card(card_id=OTHER_CARD)
        config = {**self.f.config, "cards": {**self.f.config["cards"], OTHER_CARD: "other-issue"}}
        engine = MirrorEngine(state_path=self.f.path, config=config,
                              source_loader=self.f.source, sink=self.f.sink)
        intake = MikaSourceIntake(engine, enabled=True, callbacks_deadline_guaranteed=True)
        old = intake.accept(event(card_id=OTHER_CARD))
        before = self.f.rows()[0]
        current = intake.accept(event())
        intake.after_response(current)
        rows = {row["dedupe_key"]: row for row in self.f.rows()}
        self.assertEqual(rows[old["dedupe_key"]], before)
        self.assertEqual(rows[current["dedupe_key"]]["state"], "acked")
        self.assertEqual(self.f.sink.read_calls, 1)
        self.assertEqual(len(self.f.sink.apply_calls), 1)
        self.assertEqual(self.f.sink.apply_calls[0]["issue_id"], ISSUE)

    def test_invalid_receipt_key_cannot_trigger_batch_or_touch_peer(self):
        receipt = self.f.intake.accept(event())
        before = self.f.rows()
        with mock.patch.object(self.f.engine, "deliver_batch") as batch:
            for key in (None, "", [], "has space", "x" * 865, "foreign' OR 1=1"):
                self.f.intake.after_response({**receipt, "dedupe_key": key})
            batch.assert_not_called()
        self.assertEqual(self.f.rows(), before)
        self.assertEqual(self.f.sink.apply_calls, [])


if __name__ == "__main__":
    unittest.main()
