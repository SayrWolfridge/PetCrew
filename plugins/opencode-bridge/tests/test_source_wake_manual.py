from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock


SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))

import return_journal as journal_module
from source_wake import SourceWakeState, SourceWakeValueError


SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
OTHER_SOURCE = "6f1c3e4a-2b7d-4c9e-8a5f-0d1e2f3a4b5c"
GEN = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"


def completion(index: int) -> str:
    return "completion:" + format(index, "064x")


def wake_receipt(record) -> dict:
    return {
        "provider": record.provider,
        "completion_id": record.completion_id,
        "binding_generation": record.binding_generation,
        "job_id": record.job_id,
        "workspace": r"C:\Demo\PetCrew",
        "session": "ses_manual_pickup",
    }


def queue_uuid(seed: int) -> str:
    import uuid

    return str(uuid.UUID(int=seed))


class SourceWakeManualTests(unittest.TestCase):
    def setUp(self) -> None:
        self._temporary = tempfile.TemporaryDirectory()
        self._patch_env = mock.patch.dict(
            os.environ, {"LOCALAPPDATA": self._temporary.name}
        )
        self._patch_env.start()
        self.journal = journal_module.ReturnJournal()

    def tearDown(self) -> None:
        self._patch_env.stop()
        self._temporary.cleanup()

    def _path(self, source_id: str) -> Path:
        return journal_module.journal_dir() / (
            f"{journal_module._source_key(source_id)}.json"
        )

    def _bytes(self, source_id: str) -> bytes:
        return self._path(source_id).read_bytes()

    def _snapshot(self, source_id: str = SOURCE) -> dict:
        result = self.journal.source_wake_snapshot(source_id)
        self.assertIsNotNone(result)
        return result

    def _call(self, operation: str, *args, **kwargs):
        return self.journal.update_source_wake(SOURCE, operation, *args, **kwargs)

    def _intake(self, index: int, *, provider: str = "opencode"):
        record = self.journal.intake(provider, SOURCE, completion(index), GEN)
        create = self.journal.source_wake_snapshot(SOURCE) is None
        self._call("intake_receipt", wake_receipt(record), create=create)
        return record

    def _queued_notice(self, record, *, seed: int = 1) -> dict:
        plan = self._call("prepare_notice")
        self.assertIsNotNone(plan)
        self._call(
            "record_submission",
            plan["notice_id"],
            outcome="queued",
            queue_message_id=queue_uuid(seed),
        )
        return plan

    def test_empty_state_returns_none_and_existing_empty_journal_is_unchanged(self) -> None:
        state = SourceWakeState.create(SOURCE)
        before = state.to_dict()
        self.assertIsNone(state.open_manual_pickup(SOURCE))
        self.assertEqual(state.to_dict(), before)

        self._call("status", create=True)
        saved = self._bytes(SOURCE)
        with mock.patch.object(journal_module, "_atomic_json_write") as write:
            self.assertIsNone(self._call("open_manual_pickup"))
            write.assert_not_called()
        self.assertEqual(self._bytes(SOURCE), saved)

    def test_absent_state_requires_create_false_and_leaves_no_file(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "source_wake_absent"):
            self.journal.update_source_wake(SOURCE, "open_manual_pickup")
        self.assertFalse(self._path(SOURCE).exists())

    def test_manual_open_creates_sorted_consumed_retained_lease(self) -> None:
        third = self._intake(3, provider="codex")
        first = self._intake(1)
        second = self._intake(2)
        before = self._snapshot()

        result = self._call("open_manual_pickup")

        self.assertEqual(result["source_id"], SOURCE)
        self.assertTrue(result["created"])
        self.assertTrue(result["consumed"])
        self.assertEqual(result["queue_state"], "retained_manual")
        self.assertIsNone(result["queue_message_id"])
        self.assertEqual(result["count"], 3)
        expected = sorted(
            (wake_receipt(first), wake_receipt(second), wake_receipt(third)),
            key=lambda row: (
                row["provider"], row["completion_id"],
                row["binding_generation"], row["job_id"],
            ),
        )
        self.assertEqual(
            [row["job_id"] for row in result["receipts"]],
            [row["job_id"] for row in expected],
        )
        after = self._snapshot()
        notice = after["notices"][-1]
        self.assertEqual(notice["queue_state"], "retained_manual")
        self.assertTrue(notice["consumed"])
        self.assertEqual(notice["receipts"], [
            row["provider"] + "|" + row["completion_id"] + "|" +
            row["binding_generation"] + "|" + row["job_id"]
            for row in result["receipts"]
        ])
        self.assertTrue(all(row["noticed"] for row in after["receipts"]))
        self.assertTrue(all(row["observed_in"] is None for row in after["receipts"]))
        self.assertEqual(after["seq"], before["seq"] + 1)

        result["receipts"][0]["job_id"] = "caller-mutated"
        result["notice_id"] = "caller-mutated"
        self.assertEqual(self._snapshot(), after)

    def test_existing_open_lease_is_summarized_without_observation_or_consumption(self) -> None:
        first = self._intake(1)
        self._intake(2)
        plan = self._call("prepare_notice")
        self.assertEqual(plan["count"], 2)
        before = self._snapshot()
        saved = self._bytes(SOURCE)

        result = self._call("open_manual_pickup")

        self.assertFalse(result["created"])
        self.assertFalse(result["consumed"])
        self.assertEqual(result["notice_id"], plan["notice_id"])
        self.assertEqual(result["queue_state"], "prepared")
        self.assertEqual(result["count"], 2)
        self.assertEqual(self._snapshot(), before)
        self.assertEqual(self._bytes(SOURCE), saved)
        result["receipts"][0]["job_id"] = "caller-mutated"
        self.assertEqual(self._snapshot(), before)
        self.assertEqual(first.job_id, before["receipts"][0]["job_id"])

    def test_queued_manual_pickup_keeps_delivery_latch_open_through_terminal_and_resolution(self) -> None:
        record = self._intake(1)
        plan = self._queued_notice(record)

        opened = self._call("open_manual_pickup")

        self.assertEqual(opened["notice_id"], plan["notice_id"])
        self.assertTrue(opened["consumed"])
        self.assertFalse(opened["delivery_observed"])
        notice = next(
            item for item in self._snapshot()["notices"]
            if item["notice_id"] == plan["notice_id"]
        )
        self.assertFalse(notice["delivery_observed"])
        self._call("list_pending")
        self._call("acknowledge_receipt", wake_receipt(record), verified=True)

        terminal = self._call("source_terminal", "queued-terminal-before-delivery")
        self.assertEqual(terminal["reason"], "awaiting_notice_delivery")
        self.assertFalse(terminal["closed"])
        self.assertFalse(self._snapshot()["notices"][-1]["closed"])

        resolved = self._call("resolve_notice_manual", plan["notice_id"])
        self.assertFalse(resolved["resolved"])
        self.assertEqual(resolved["reason"], "awaiting_notice_delivery")
        self.assertFalse(self._snapshot()["notices"][-1]["closed"])

        late = self._intake(2)
        self._call("consume_notice", plan["notice_id"])
        delivered_terminal = self._call("source_terminal", "queued-terminal-after-delivery")
        self.assertTrue(delivered_terminal["closed"])
        self.assertEqual(delivered_terminal["plan"]["count"], 1)
        self.assertEqual(delivered_terminal["plan"]["receipts"][0]["job_id"], late.job_id)

    def test_legacy_delivery_latch_defaults_by_closed_state_and_rejects_non_boolean(self) -> None:
        record = self._intake(1)
        plan = self._queued_notice(record)
        legacy_open = self._snapshot()
        legacy_open["notices"][0]["consumed"] = True
        legacy_open["notices"][0].pop("delivery_observed")
        loaded_open = SourceWakeState.from_dict(legacy_open).to_dict()
        self.assertFalse(loaded_open["notices"][0]["delivery_observed"])

        self._call("consume_notice", plan["notice_id"])
        self._call("source_terminal", "close-delivered-legacy")
        legacy_closed = self._snapshot()
        legacy_closed["notices"][0].pop("delivery_observed")
        loaded_closed = SourceWakeState.from_dict(legacy_closed).to_dict()
        self.assertTrue(loaded_closed["notices"][0]["delivery_observed"])

        malformed = self._snapshot()
        malformed["notices"][0]["delivery_observed"] = 1
        with self.assertRaisesRegex(SourceWakeValueError, "delivery_observed must be a boolean"):
            SourceWakeState.from_dict(malformed)

    def test_closed_consume_is_idempotent_but_unknown_notice_stays_an_error(self) -> None:
        record = self._intake(1)
        plan = self._queued_notice(record)
        self._call("consume_notice", plan["notice_id"])
        self._call("source_terminal", "close-before-repeat")

        closed_repeat = self._call("consume_notice", plan["notice_id"])
        self.assertEqual(closed_repeat["status"], "already_closed")
        self.assertTrue(closed_repeat["duplicate"])
        self.assertTrue(closed_repeat["delivery_observed"])
        with self.assertRaisesRegex(SourceWakeValueError, "known notice_id"):
            self._call("consume_notice", "notice-unknown")

    def test_closed_failed_read_receipt_gets_manual_context_and_existing_ack_path(self) -> None:
        record = self._intake(1)
        plan = self._queued_notice(record)
        self._call("consume_notice", plan["notice_id"])
        listed = self._call("list_pending")
        self.assertEqual(listed["count"], 1)
        self.assertEqual(listed["receipts"][0]["job_id"], record.job_id)
        before_close = self._snapshot()
        old_observation = before_close["receipts"][0]["observed_in"]

        terminal = self._call("source_terminal", "terminal-read-failed")
        self.assertTrue(terminal["closed"])
        self.assertIsNone(terminal["plan"])
        closed = self._snapshot()
        self.assertEqual(closed["receipts"][0]["state"], "pending")
        self.assertEqual(closed["receipts"][0]["observed_in"], old_observation)

        manual = self._call("open_manual_pickup")
        self.assertTrue(manual["created"])
        self.assertEqual(manual["queue_state"], "retained_manual")
        self.assertTrue(manual["consumed"])
        self.assertEqual([row["job_id"] for row in manual["receipts"]], [record.job_id])
        staged = self._snapshot()
        self.assertEqual(staged["receipts"][0]["observed_in"], old_observation)

        self._call("list_pending")
        ack = self._call("acknowledge_receipt", wake_receipt(record), verified=True)
        self.assertEqual(ack["status"], "acknowledged")
        self.assertEqual(self._snapshot()["receipts"][0]["state"], "acknowledged")

    def test_uncertain_notice_manual_resolution_allows_one_fresh_delta(self) -> None:
        old = self._intake(1)
        plan = self._call("prepare_notice")
        self._call("record_submission", plan["notice_id"], outcome="uncertain")
        self._call("consume_notice", plan["notice_id"])
        self._call("list_pending")
        ack = self._call("acknowledge_receipt", wake_receipt(old), verified=True)
        self.assertEqual(ack["status"], "acknowledged")
        fresh = self._intake(2)

        terminal = self._call("source_terminal", "uncertain-terminal")
        self.assertEqual(terminal["reason"], "uncertain notice retained")
        self.assertIsNone(terminal["plan"])
        self.assertIsNone(self._call("prepare_notice"))
        before_resolve = self._snapshot()
        old_notice = before_resolve["notices"][-1]
        self.assertFalse(old_notice["closed"])
        self.assertEqual(old_notice["queue_state"], "uncertain")

        resolved = self._call("resolve_notice_manual", plan["notice_id"])
        self.assertEqual(resolved["reason"], "manual_retained")
        self.assertTrue(resolved["resolved"])
        self.assertFalse(resolved["duplicate"])
        self.assertIsNone(resolved["plan"])
        after = self._snapshot()
        closed = next(n for n in after["notices"] if n["notice_id"] == plan["notice_id"])
        self.assertTrue(closed["closed"])
        self.assertEqual(closed["queue_state"], "uncertain")
        self.assertIsNone(closed["queue_message_id"])
        old_row = next(row for row in after["receipts"] if row["job_id"] == old.job_id)
        fresh_row = next(row for row in after["receipts"] if row["job_id"] == fresh.job_id)
        self.assertEqual(old_row["state"], "acknowledged")
        self.assertEqual(old_row["observed_in"], plan["notice_id"])
        self.assertEqual(fresh_row["state"], "pending")
        self.assertIsNone(fresh_row["observed_in"])

        new_plan = self._call("prepare_notice")
        self.assertEqual(new_plan["count"], 1)
        self.assertEqual(new_plan["receipts"][0]["job_id"], fresh.job_id)
        self.assertIsNone(self._call("prepare_notice"))

    def test_unconsumed_and_prepared_notices_remain_open(self) -> None:
        self._intake(1)
        plan = self._call("prepare_notice")
        before = self._snapshot()
        unconsumed = self._call("resolve_notice_manual", plan["notice_id"])
        self.assertEqual(unconsumed["reason"], "unconsumed")
        self.assertFalse(unconsumed["resolved"])
        self.assertEqual(self._snapshot(), before)

        self._call("consume_notice", plan["notice_id"])
        before = self._snapshot()
        prepared = self._call("resolve_notice_manual", plan["notice_id"])
        self.assertEqual(prepared["reason"], "pending_submission")
        self.assertFalse(prepared["resolved"])
        self.assertEqual(self._snapshot(), before)

    def test_manual_resolution_duplicate_does_not_touch_newer_open_lease(self) -> None:
        self._intake(1)
        old = self._call("open_manual_pickup")
        first = self._call("resolve_notice_manual", old["notice_id"])
        self.assertTrue(first["resolved"])
        self._intake(2)
        newer = self._call("prepare_notice")
        before = self._snapshot()

        duplicate = self._call("resolve_notice_manual", old["notice_id"])

        self.assertEqual(duplicate["reason"], "already_closed")
        self.assertTrue(duplicate["duplicate"])
        self.assertTrue(duplicate["resolved"])
        self.assertIsNone(duplicate["plan"])
        self.assertEqual(self._snapshot(), before)
        self.assertEqual(self._snapshot()["notices"][-1]["notice_id"], newer["notice_id"])
        self.assertFalse(self._snapshot()["notices"][-1]["closed"])

    def test_invalid_foreign_and_unknown_resolution_inputs_keep_exact_state(self) -> None:
        self._intake(1)
        manual = self._call("open_manual_pickup")
        before = self._snapshot()
        saved = self._bytes(SOURCE)
        engine = SourceWakeState.from_dict(before)
        with self.assertRaises(SourceWakeValueError):
            engine.resolve_notice_manual(OTHER_SOURCE, manual["notice_id"])
        self.assertEqual(engine.to_dict(), before)
        with self.assertRaises(SourceWakeValueError):
            engine.open_manual_pickup(OTHER_SOURCE)
        self.assertEqual(engine.to_dict(), before)
        with self.assertRaisesRegex(RuntimeError, "source_wake_absent"):
            self.journal.update_source_wake(
                OTHER_SOURCE, "resolve_notice_manual", manual["notice_id"]
            )
        for source_id, notice_id in (
            (SOURCE, ""),
            (SOURCE, "bad\u0001token"),
            (SOURCE, "n" * 201),
            (SOURCE, "unknown-notice"),
        ):
            with self.subTest(source_id=source_id, notice_id=notice_id):
                with self.assertRaises(SourceWakeValueError):
                    self.journal.update_source_wake(
                        source_id, "resolve_notice_manual", notice_id
                    )
                self.assertEqual(self._snapshot(), before)
                self.assertEqual(self._bytes(SOURCE), saved)

    def test_queued_manual_resolution_preserves_queue_evidence_and_pending_rows(self) -> None:
        record = self._intake(1)
        queue_id = queue_uuid(91)
        plan = self._call("prepare_notice")
        self._call(
            "record_submission", plan["notice_id"],
            outcome="queued", queue_message_id=queue_id,
        )
        self._call("consume_notice", plan["notice_id"])
        self._call("list_pending")
        before_row = self._snapshot()["receipts"][0]

        resolved = self._call("resolve_notice_manual", plan["notice_id"])

        self.assertTrue(resolved["resolved"])
        self.assertEqual(resolved["pending_count"], 1)
        self.assertIsNone(resolved["plan"])
        snapshot = self._snapshot()
        notice = snapshot["notices"][-1]
        self.assertTrue(notice["closed"])
        self.assertEqual(notice["queue_state"], "queued")
        self.assertEqual(notice["queue_message_id"], queue_id)
        self.assertEqual(snapshot["receipts"][0], before_row)

    def test_closed_duplicate_manual_pickup_returns_that_exact_lease(self) -> None:
        first = self._intake(1)
        opened = self._call("open_manual_pickup")
        self._call("resolve_notice_manual", opened["notice_id"])
        second = self._intake(2)
        current = self._call("open_manual_pickup")
        self.assertNotEqual(current["notice_id"], opened["notice_id"])
        self.assertEqual(current["queue_state"], "retained_manual")
        self.assertEqual(
            {row["job_id"] for row in current["receipts"]},
            {first.job_id, second.job_id},
        )
        self.assertEqual(current["count"], 2)

    def test_closed_notice_history_stays_at_existing_64_bound(self) -> None:
        state = SourceWakeState.create(SOURCE)
        closed_ids = []
        for index in range(65):
            row = {
                "provider": "opencode",
                "completion_id": completion(index),
                "binding_generation": GEN,
                "job_id": f"job-{index}",
            }
            state.intake_receipt(SOURCE, row)
            plan = state.prepare_notice(SOURCE)
            self.assertIsNotNone(plan)
            state.record_submission(
                SOURCE, plan["notice_id"], outcome="no_spawn"
            )
            state.consume_notice(SOURCE, plan["notice_id"])
            resolved = state.resolve_notice_manual(SOURCE, plan["notice_id"])
            self.assertTrue(resolved["resolved"])
            closed_ids.append(plan["notice_id"])
        saved = state.to_dict()
        self.assertEqual(len(saved["notices"]), 64)
        self.assertNotIn(closed_ids[0], {n["notice_id"] for n in saved["notices"]})
        self.assertTrue(all(n["closed"] for n in saved["notices"]))

    def test_manual_lease_resolution_survives_reload_with_receipt_fields(self) -> None:
        record = self._intake(1)
        opened = self._call("open_manual_pickup")
        self._call("list_pending")
        self._call("resolve_notice_manual", opened["notice_id"])
        before = self._snapshot()
        reloaded = journal_module.ReturnJournal().source_wake_snapshot(SOURCE)
        self.assertEqual(reloaded, before)
        notice = next(n for n in reloaded["notices"] if n["notice_id"] == opened["notice_id"])
        self.assertTrue(notice["closed"])
        self.assertEqual(notice["queue_state"], "retained_manual")
        self.assertIsNone(notice["queue_message_id"])
        row = next(r for r in reloaded["receipts"] if r["job_id"] == record.job_id)
        self.assertTrue(row["noticed"])
        self.assertEqual(row["observed_in"], opened["notice_id"])
        self.assertEqual(row["state"], "pending")

    def test_journal_wrapper_changed_only_write_and_result_alias_isolation(self) -> None:
        self._call("status", create=True)
        before = self._bytes(SOURCE)
        with mock.patch.object(journal_module, "_atomic_json_write") as write:
            self.assertIsNone(self._call("open_manual_pickup"))
            write.assert_not_called()
        self.assertEqual(self._bytes(SOURCE), before)

        record = self._intake(1)
        with mock.patch.object(
            journal_module, "_atomic_json_write", wraps=journal_module._atomic_json_write
        ) as write:
            opened = self._call("open_manual_pickup")
            self.assertEqual(write.call_count, 1)
        snapshot = self._snapshot()
        opened["receipts"][0]["job_id"] = "caller-mutated"
        opened["created"] = False
        self.assertEqual(self._snapshot(), snapshot)

        with mock.patch.object(
            journal_module, "_atomic_json_write", wraps=journal_module._atomic_json_write
        ) as write:
            resolved = self._call("resolve_notice_manual", snapshot["notices"][-1]["notice_id"])
            self.assertEqual(write.call_count, 1)
        resolved["reason"] = "caller-mutated"
        self.assertTrue(self._snapshot()["notices"][-1]["closed"])
        self.assertEqual(self._snapshot()["receipts"][0]["job_id"], record.job_id)

    def test_duplicate_resolution_and_empty_open_do_not_write(self) -> None:
        self._intake(1)
        opened = self._call("open_manual_pickup")
        self._call("resolve_notice_manual", opened["notice_id"])
        before = self._bytes(SOURCE)
        with mock.patch.object(journal_module, "_atomic_json_write") as write:
            duplicate = self._call("resolve_notice_manual", opened["notice_id"])
            write.assert_not_called()
        self.assertTrue(duplicate["duplicate"])
        self.assertEqual(self._bytes(SOURCE), before)

    def test_atomic_write_failure_restores_manual_resolution_state_and_bytes(self) -> None:
        record = self._intake(1)
        opened = self._call("open_manual_pickup")
        self._call("list_pending")
        before_state = self._snapshot()
        before_bytes = self._bytes(SOURCE)
        with mock.patch.object(
            journal_module,
            "_atomic_json_write",
            side_effect=OSError("fixture-write-failure"),
        ):
            with self.assertRaisesRegex(OSError, "fixture-write-failure"):
                self._call("resolve_notice_manual", opened["notice_id"])
        self.assertEqual(self._snapshot(), before_state)
        self.assertEqual(self._bytes(SOURCE), before_bytes)
        self.assertEqual(self._snapshot()["receipts"][0]["job_id"], record.job_id)


if __name__ == "__main__":
    unittest.main()
