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
        "session": "ses_retention",
    }


def queue_uuid(seed: int) -> str:
    import uuid

    return str(uuid.UUID(int=seed))


class SourceWakeRetentionTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmpdir = tempfile.mkdtemp()
        self._patch_env = mock.patch.dict(
            os.environ, {"LOCALAPPDATA": self._tmpdir}
        )
        self._patch_env.start()
        self.journal = journal_module.ReturnJournal()

    def tearDown(self) -> None:
        self._patch_env.stop()
        shutil.rmtree(self._tmpdir, ignore_errors=True)

    def _path(self, source_id: str) -> Path:
        return journal_module.journal_dir() / (
            f"{journal_module._source_key(source_id)}.json"
        )

    def _raw(self, source_id: str) -> dict:
        return json.loads(self._path(source_id).read_text(encoding="utf-8"))

    def _bytes(self, source_id: str) -> bytes:
        return self._path(source_id).read_bytes()

    def _loaded(self, source_id: str) -> journal_module.SourceJournal:
        return journal_module.SourceJournal.load(
            journal_module._source_key(source_id)
        )

    def _close(self, record) -> None:
        self.journal.transition(record.job_id, journal_module.FINISHED)
        self.journal.mark_bookkeeping(record.job_id, closed=True)

    def _intake(
        self,
        source_id: str,
        index: int,
        *,
        provider: str = "opencode",
        wake: bool = True,
        wake_create: bool = False,
    ):
        record = self.journal.intake(
            provider, source_id, completion(index), GEN
        )
        if wake:
            self.journal.update_source_wake(
                source_id,
                "intake_receipt",
                wake_receipt(record),
                create=wake_create,
            )
        return record

    def _fill_pending_source(
        self, source_id: str, count: int, *, provider: str = "opencode"
    ) -> list:
        records = []
        for index in range(count):
            record = self.journal.intake(
                provider, source_id, completion(index), GEN
            )
            self._close(record)
            self.journal.update_source_wake(
                source_id,
                "intake_receipt",
                wake_receipt(record),
                create=(index == 0),
            )
            records.append(record)
        return records

    def test_prune_removes_only_absent_acknowledged_rows(self) -> None:
        pending = self._intake(SOURCE, 1, wake_create=True)
        acknowledged_one = self._intake(SOURCE, 2)
        acknowledged_two = self._intake(SOURCE, 3, provider="codex")
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.journal.update_source_wake(SOURCE, "consume_notice", plan["notice_id"])
        self.journal.update_source_wake(SOURCE, "list_pending")
        for record in (acknowledged_one, acknowledged_two):
            result = self.journal.update_source_wake(
                SOURCE, "acknowledge_receipt", wake_receipt(record), verified=True
            )
            self.assertEqual(result["status"], "acknowledged")
        before = self.journal.source_wake_snapshot(SOURCE)
        notices_before = json.dumps(before["notices"], sort_keys=True)
        tokens_before = json.dumps(before["terminal_tokens"], sort_keys=True)

        removed = self.journal.update_source_wake(
            SOURCE,
            "prune_acknowledged",
            [pending.job_id],
        )
        self.assertEqual(removed["removed_count"], 2)
        after = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(
            [row["job_id"] for row in after["receipts"]], [pending.job_id]
        )
        self.assertEqual(after["receipts"][0]["state"], "pending")
        self.assertEqual(
            json.dumps(after["notices"], sort_keys=True), notices_before
        )
        self.assertEqual(
            json.dumps(after["terminal_tokens"], sort_keys=True), tokens_before
        )
        self.assertEqual(after["source_id"], SOURCE)
        self.assertEqual(len(after["notices"]), 1)
        self.assertIsNone(
            self.journal.update_source_wake(SOURCE, "prepare_notice")
        )

        no_op = self.journal.update_source_wake(
            SOURCE, "prune_acknowledged", [pending.job_id]
        )
        self.assertEqual(no_op["removed_count"], 0)
        self.assertEqual(
            self.journal.source_wake_snapshot(SOURCE)["receipts"],
            after["receipts"],
        )

    def test_prune_validates_input_and_exposes_allowlist_guard(self) -> None:
        keep = self._intake(SOURCE, 1, wake_create=True)
        drop = self._intake(SOURCE, 2)
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.journal.update_source_wake(SOURCE, "consume_notice", plan["notice_id"])
        self.journal.update_source_wake(SOURCE, "list_pending")
        self.journal.update_source_wake(
            SOURCE, "acknowledge_receipt", wake_receipt(drop), verified=True
        )
        baseline = self.journal.source_wake_snapshot(SOURCE)
        baseline_json = json.dumps(baseline, sort_keys=True)
        invalid = [
            "not-a-list",
            (),
            ["ok", "ok"],
            [""],
            ["pipe|job"],
            ["control" + chr(7)],
            [1],
            [keep.job_id, keep.job_id],
        ]
        for value in invalid:
            with self.subTest(value=value):
                with self.assertRaises(SourceWakeValueError):
                    self.journal.update_source_wake(
                        SOURCE, "prune_acknowledged", value
                    )
                self.assertEqual(
                    json.dumps(
                        self.journal.source_wake_snapshot(SOURCE), sort_keys=True
                    ),
                    baseline_json,
                )
        too_many = [f"job-{index:05d}" for index in range(513)]
        with self.assertRaises(SourceWakeValueError):
            self.journal.update_source_wake(
                SOURCE, "prune_acknowledged", too_many
            )
        self.assertEqual(
            json.dumps(self.journal.source_wake_snapshot(SOURCE), sort_keys=True),
            baseline_json,
        )
        standalone = SourceWakeState.create(SOURCE)
        with self.assertRaises(SourceWakeValueError):
            standalone.prune_acknowledged(OTHER_SOURCE, [])
        with self.assertRaises(RuntimeError) as absent:
            self.journal.update_source_wake(
                OTHER_SOURCE, "prune_acknowledged", []
            )
        self.assertIn("source_wake_absent", str(absent.exception))
        self.assertFalse(self._path(OTHER_SOURCE).exists())

    def test_real64_pending_terminal_closed_capacity_error_preserves_all(
        self,
    ) -> None:
        records = self._fill_pending_source(SOURCE, 64)
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.assertEqual(plan["count"], 64)
        baseline = self._bytes(SOURCE)
        with self.assertRaises(RuntimeError) as caught:
            self.journal.intake("opencode", SOURCE, completion(64), GEN)
        self.assertIn("relay_source_capacity", str(caught.exception))
        self.assertEqual(self._bytes(SOURCE), baseline)
        loaded = self._loaded(SOURCE)
        self.assertEqual(len(loaded.records), 64)
        self.assertEqual(
            {record.job_id for record in loaded.records},
            {record.job_id for record in records},
        )
        fresh = journal_module.ReturnJournal()
        snapshot = fresh.source_wake_snapshot(SOURCE)
        self.assertEqual(len(snapshot["receipts"]), 64)
        self.assertTrue(
            all(row["state"] == "pending" for row in snapshot["receipts"])
        )
        self.assertEqual(len(snapshot["notices"]), 1)

    def test_ack_one_then_intake_evicts_and_prunes_only_its_mirror(self) -> None:
        records = self._fill_pending_source(SOURCE, 64)
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.journal.update_source_wake(SOURCE, "consume_notice", plan["notice_id"])
        self.journal.update_source_wake(SOURCE, "list_pending")
        accepted = self.journal.update_source_wake(
            SOURCE, "acknowledge_receipt", wake_receipt(records[0]), verified=True
        )
        self.assertEqual(accepted["status"], "acknowledged")
        before = self.journal.source_wake_snapshot(SOURCE)
        new_record = self.journal.intake(
            "opencode", SOURCE, completion(64), GEN
        )
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", wake_receipt(new_record)
        )
        snapshot = self.journal.source_wake_snapshot(SOURCE)
        jobs = {row["job_id"] for row in snapshot["receipts"]}
        self.assertEqual(len(snapshot["receipts"]), 64)
        self.assertNotIn(records[0].job_id, jobs)
        expected = {record.job_id for record in records[1:]} | {new_record.job_id}
        self.assertEqual(jobs, expected)
        self.assertTrue(
            all(row["state"] == "pending" for row in snapshot["receipts"])
        )
        self.assertEqual(len(snapshot["notices"]), 1)
        self.assertEqual(
            snapshot["notices"][0]["receipts"],
            before["notices"][0]["receipts"],
        )
        canonical = self._loaded(SOURCE)
        self.assertEqual(len(canonical.records), 64)
        self.assertNotIn(
            records[0].job_id, {record.job_id for record in canonical.records}
        )
        self.assertIn(
            new_record.job_id, {record.job_id for record in canonical.records}
        )

    def test_queued_but_unread_wake_row_stays_protected(self) -> None:
        with mock.patch.object(
            journal_module, "MAX_RECEIPT_SUMMARIES_PER_SOURCE", 3
        ):
            records = self._fill_pending_source(SOURCE, 3)
            plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
            recorded = self.journal.update_source_wake(
                SOURCE,
                "record_submission",
                plan["notice_id"],
                outcome="queued",
                queue_message_id=queue_uuid(5),
            )
            self.assertEqual(recorded["queue_state"], "queued")
            baseline = self._bytes(SOURCE)
            with self.assertRaises(RuntimeError) as caught:
                self.journal.intake(
                    "opencode", SOURCE, completion(3), GEN
                )
            self.assertIn("relay_source_capacity", str(caught.exception))
            self.assertEqual(self._bytes(SOURCE), baseline)
            snapshot = self.journal.source_wake_snapshot(SOURCE)
            self.assertEqual(len(snapshot["receipts"]), 3)
            self.assertTrue(
                all(row["state"] == "pending" for row in snapshot["receipts"])
            )
            self.assertEqual(snapshot["notices"][0]["queue_state"], "queued")
            self.assertEqual(len(self._loaded(SOURCE).records), 3)
            self.assertEqual(
                {record.job_id for record in self._loaded(SOURCE).records},
                {record.job_id for record in records},
            )

    def test_global_capacity_evicts_only_eligible_across_sources(self) -> None:
        with mock.patch.object(
            journal_module, "MAX_RECEIPT_SUMMARIES_PER_SOURCE", 4
        ), mock.patch.object(journal_module, "MAX_JOURNAL_RECORDS", 6):
            protected = self._fill_pending_source(SOURCE, 3)
            acknowledged = self._intake(OTHER_SOURCE, 101, wake_create=True)
            self._close(acknowledged)
            historical = self._intake(OTHER_SOURCE, 102, wake=False)
            self._close(historical)
            active = self._intake(OTHER_SOURCE, 103, wake=False)
            plan = self.journal.update_source_wake(
                OTHER_SOURCE, "prepare_notice"
            )
            self.journal.update_source_wake(
                OTHER_SOURCE, "consume_notice", plan["notice_id"]
            )
            self.journal.update_source_wake(OTHER_SOURCE, "list_pending")
            ack = self.journal.update_source_wake(
                OTHER_SOURCE,
                "acknowledge_receipt",
                wake_receipt(acknowledged),
                verified=True,
            )
            self.assertEqual(ack["status"], "acknowledged")
            protected_wake_before = self.journal.source_wake_snapshot(SOURCE)
            first = self.journal.intake(
                "opencode", SOURCE, completion(100), GEN
            )
            self.assertIsNotNone(first)
            source_records = self._loaded(SOURCE).records
            self.assertEqual(len(source_records), 4)
            self.assertTrue(
                {record.job_id for record in source_records}
                >= {record.job_id for record in protected}
            )
            self.assertIn(first.job_id, {r.job_id for r in source_records})
            self.assertEqual(
                self.journal.source_wake_snapshot(SOURCE),
                protected_wake_before,
            )
            other_records = {
                record.job_id for record in self._loaded(OTHER_SOURCE).records
            }
            self.assertNotIn(acknowledged.job_id, other_records)
            self.assertEqual(
                other_records, {historical.job_id, active.job_id}
            )
            other_snapshot = self.journal.source_wake_snapshot(OTHER_SOURCE)
            self.assertEqual(other_snapshot["receipts"], [])

            second = self.journal.intake(
                "opencode", OTHER_SOURCE, completion(104), GEN
            )
            self.assertIsNotNone(second)
            final_records = {
                record.job_id for record in self._loaded(OTHER_SOURCE).records
            }
            self.assertNotIn(historical.job_id, final_records)
            self.assertIn(active.job_id, final_records)
            self.assertIn(second.job_id, final_records)
            self.assertEqual(
                self.journal.source_wake_snapshot(SOURCE),
                protected_wake_before,
            )
            self.assertEqual(len(self._loaded(SOURCE).records), 4)

    def test_legacy_absent_wake_state_keeps_existing_policy(self) -> None:
        with mock.patch.object(
            journal_module, "MAX_RECEIPT_SUMMARIES_PER_SOURCE", 3
        ):
            records = []
            for index in range(3):
                record = self.journal.intake(
                    "opencode", SOURCE, completion(index), GEN
                )
                self._close(record)
                records.append(record)
            self.assertIsNone(self._loaded(SOURCE).source_wake)
            newcomer = self.journal.intake(
                "opencode", SOURCE, completion(3), GEN
            )
            self.assertIsNotNone(newcomer)
            raw = self._raw(SOURCE)
            self.assertNotIn("source_wake", raw)
            jobs = {entry["job_id"] for entry in raw["records"]}
            self.assertEqual(len(jobs), 3)
            self.assertNotIn(records[0].job_id, jobs)
            self.assertIn(records[1].job_id, jobs)
            self.assertIn(records[2].job_id, jobs)
            self.assertIn(newcomer.job_id, jobs)
            self.assertIsNone(self._loaded(SOURCE).source_wake)

    def test_trim_shares_retention_eligibility(self) -> None:
        records = []
        with mock.patch.object(
            journal_module, "MAX_RECEIPT_SUMMARIES_PER_SOURCE", 80
        ):
            for index in range(70):
                record = self.journal.intake(
                    "opencode", SOURCE, completion(index), GEN
                )
                self._close(record)
                records.append(record)
            for index in range(5):
                self.journal.update_source_wake(
                    SOURCE,
                    "intake_receipt",
                    wake_receipt(records[index]),
                    create=(index == 0),
                )
        source = self._loaded(SOURCE)
        self.assertEqual(len(source.records), 70)
        protected_ids = {records[index].job_id for index in range(5)}
        source._trim()
        self.assertEqual(len(source.records), 64)
        remaining = {record.job_id for record in source.records}
        self.assertTrue(protected_ids <= remaining)
        removed = {record.job_id for record in records} - remaining
        self.assertEqual(len(removed), 6)
        self.assertTrue(removed.isdisjoint(protected_ids))
        self.assertEqual(len(self._loaded(SOURCE).records), 64)
        snapshot = journal_module.ReturnJournal().source_wake_snapshot(SOURCE)
        self.assertEqual(len(snapshot["receipts"]), 5)
        self.assertTrue(
            all(row["state"] == "pending" for row in snapshot["receipts"])
        )

    def test_persistence_failure_restores_records_and_prepared_wake(self) -> None:
        eligible = self._intake(SOURCE, 1, wake_create=True)
        self._close(eligible)
        second = self._intake(SOURCE, 2)
        third = self._intake(SOURCE, 3)
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.assertEqual(plan["count"], 3)
        self.journal.update_source_wake(SOURCE, "consume_notice", plan["notice_id"])
        self.journal.update_source_wake(SOURCE, "list_pending")
        ack = self.journal.update_source_wake(
            SOURCE, "acknowledge_receipt", wake_receipt(eligible), verified=True
        )
        self.assertEqual(ack["status"], "acknowledged")
        baseline = self._bytes(SOURCE)
        before = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(before["notices"][0]["queue_state"], "prepared")
        with mock.patch.object(
            journal_module, "MAX_RECEIPT_SUMMARIES_PER_SOURCE", 3
        ), mock.patch.object(
            journal_module,
            "_atomic_json_write",
            side_effect=OSError("fixture-write-failure"),
        ):
            with self.assertRaises(OSError):
                self.journal.intake(
                    "opencode", SOURCE, completion(4), GEN
                )
        self.assertEqual(self._bytes(SOURCE), baseline)
        after = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(after, before)
        self.assertEqual(after["notices"][0]["queue_state"], "prepared")
        self.assertEqual(after["receipts"][0]["state"], "acknowledged")
        self.assertEqual(len(self._loaded(SOURCE).records), 3)
        with mock.patch.object(
            journal_module, "MAX_RECEIPT_SUMMARIES_PER_SOURCE", 3
        ):
            newcomer = self.journal.intake(
                "opencode", SOURCE, completion(4), GEN
            )
        self.assertIsNotNone(newcomer)
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", wake_receipt(newcomer)
        )
        jobs = {
            record.job_id for record in self._loaded(SOURCE).records
        }
        self.assertNotIn(eligible.job_id, jobs)
        self.assertEqual(
            jobs,
            {second.job_id, third.job_id, newcomer.job_id},
        )
        snapshot = self.journal.source_wake_snapshot(SOURCE)
        mirror = {row["job_id"] for row in snapshot["receipts"]}
        self.assertNotIn(eligible.job_id, mirror)
        self.assertEqual(
            mirror, {second.job_id, third.job_id, newcomer.job_id}
        )
        self.assertEqual(snapshot["notices"][0]["queue_state"], "prepared")

    def test_fresh_reload_preserves_pending_protection(self) -> None:
        with mock.patch.object(
            journal_module, "MAX_RECEIPT_SUMMARIES_PER_SOURCE", 3
        ):
            records = self._fill_pending_source(SOURCE, 3)
            baseline = self._bytes(SOURCE)
            fresh = journal_module.ReturnJournal()
            snapshot = fresh.source_wake_snapshot(SOURCE)
            self.assertEqual(len(snapshot["receipts"]), 3)
            self.assertTrue(
                all(row["state"] == "pending" for row in snapshot["receipts"])
            )
            with self.assertRaises(RuntimeError) as caught:
                fresh.intake("opencode", SOURCE, completion(3), GEN)
            self.assertIn("relay_source_capacity", str(caught.exception))
            self.assertEqual(self._bytes(SOURCE), baseline)
            self.assertEqual(
                {record.job_id for record in self._loaded(SOURCE).records},
                {record.job_id for record in records},
            )

    def test_pruning_never_touches_another_source(self) -> None:
        with mock.patch.object(
            journal_module, "MAX_RECEIPT_SUMMARIES_PER_SOURCE", 1
        ):
            mine = self._intake(SOURCE, 1, wake_create=True)
            self._close(mine)
            plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
            self.journal.update_source_wake(
                SOURCE, "consume_notice", plan["notice_id"]
            )
            self.journal.update_source_wake(SOURCE, "list_pending")
            accepted = self.journal.update_source_wake(
                SOURCE, "acknowledge_receipt", wake_receipt(mine), verified=True
            )
            self.assertEqual(accepted["status"], "acknowledged")
            theirs = self._intake(OTHER_SOURCE, 51, wake_create=True)
            self._close(theirs)
            other_baseline = self._bytes(OTHER_SOURCE)
            other_snapshot = self.journal.source_wake_snapshot(OTHER_SOURCE)
            newcomer = self._intake(SOURCE, 2)
            self.assertIsNotNone(newcomer)
            self.assertEqual(self._bytes(OTHER_SOURCE), other_baseline)
            self.assertEqual(
                self.journal.source_wake_snapshot(OTHER_SOURCE),
                other_snapshot,
            )
            snapshot = self.journal.source_wake_snapshot(SOURCE)
            self.assertEqual(
                [row["job_id"] for row in snapshot["receipts"]],
                [newcomer.job_id],
            )
            self.assertNotIn(
                mine.job_id, {row["job_id"] for row in snapshot["receipts"]}
            )
            self.assertEqual(
                [
                    row["job_id"]
                    for row in self.journal.source_wake_snapshot(OTHER_SOURCE)[
                        "receipts"
                    ]
                ],
                [theirs.job_id],
            )


if __name__ == "__main__":
    unittest.main()
