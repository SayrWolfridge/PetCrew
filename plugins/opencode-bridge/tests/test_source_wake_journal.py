from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest import mock


SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))

import return_journal as journal_module
from source_wake import SourceWakeValueError

SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
OTHER_SOURCE = "6f1c3e4a-2b7d-4c9e-8a5f-0d1e2f3a4b5c"
GEN = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"


def receipt(
    index: int,
    *,
    provider: str | None = None,
    generation: str = GEN,
    job_id: str | None = None,
) -> dict:
    return {
        "provider": provider or ("codex" if index % 3 == 0 else "opencode"),
        "completion_id": "completion:" + format(index, "064x"),
        "binding_generation": generation,
        "job_id": job_id or f"job-{index:05d}",
        "workspace": r"C:\Demo\PetCrew",
        "session": f"ses_{index:05d}",
    }


class SourceWakeJournalTests(unittest.TestCase):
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

    def _raw(self, source_id: str) -> dict | None:
        path = self._path(source_id)
        if not path.exists():
            return None
        return json.loads(path.read_text(encoding="utf-8"))

    def _bytes(self, source_id: str) -> bytes | None:
        path = self._path(source_id)
        return path.read_bytes() if path.exists() else None

    def _write_payload(self, source_id: str, payload: dict) -> bytes:
        path = self._path(source_id)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(
            json.dumps(payload, ensure_ascii=False, separators=(",", ":")),
            encoding="utf-8",
        )
        return path.read_bytes()

    def _legacy_payload(
        self,
        source_id: str,
        records: list,
        *,
        pending_drain: list | None = None,
        status_outbox: list | None = None,
        next_sequence: int = 7,
    ) -> dict:
        return {
            "schema_version": journal_module.JOURNAL_VERSION,
            "source_key": journal_module._source_key(source_id),
            "next_sequence": next_sequence,
            "records": [record.to_dict() for record in records],
            "pending_drain": pending_drain or [],
            "status_outbox": status_outbox or [],
        }

    def _record(self, provider: str, completion_index: int) -> object:
        return journal_module.ReturnRecord(
            provider,
            SOURCE,
            "completion:" + format(completion_index, "064x"),
            GEN,
        )

    def test_legacy_journal_loads_with_none_snapshot_and_zero_writes(self) -> None:
        record = self._record("codex", 1)
        original = self._write_payload(
            SOURCE,
            self._legacy_payload(
                SOURCE,
                [record],
                pending_drain=[record.job_id],
                status_outbox=[{"sequence": 4}],
                next_sequence=9,
            ),
        )
        with mock.patch.object(
            journal_module,
            "_atomic_json_write",
            wraps=journal_module._atomic_json_write,
        ) as writer:
            self.assertIsNone(self.journal.source_wake_snapshot(SOURCE))
            self.assertIsNone(self.journal.source_wake_snapshot(SOURCE))
            self.assertEqual(
                self.journal.pending_drain_items(SOURCE), [record.job_id]
            )
            self.assertEqual(writer.call_count, 0)
        self.assertEqual(self._bytes(SOURCE), original)
        raw = self._raw(SOURCE)
        self.assertNotIn("source_wake", raw)
        self.assertEqual(raw["next_sequence"], 9)
        self.assertEqual(len(raw["records"]), 1)

    def test_absent_state_requires_explicit_create(self) -> None:
        with self.assertRaises(RuntimeError) as caught:
            self.journal.update_source_wake(SOURCE, "status")
        self.assertIn("source_wake_absent", str(caught.exception))
        self.assertIsNone(self.journal.source_wake_snapshot(SOURCE))
        self.assertFalse(self._path(SOURCE).exists())

    def test_fresh_explicit_create_writes_same_journal_metadata(self) -> None:
        accepted = self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        self.assertTrue(accepted["accepted"])
        raw = self._raw(SOURCE)
        self.assertEqual(raw["schema_version"], journal_module.JOURNAL_VERSION)
        self.assertEqual(raw["source_key"], journal_module._source_key(SOURCE))
        self.assertEqual(raw["next_sequence"], 1)
        self.assertEqual(raw["records"], [])
        self.assertEqual(raw["pending_drain"], [])
        self.assertEqual(raw["status_outbox"], [])
        self.assertIn("source_wake", raw)
        self.assertEqual(raw["source_wake"]["source_id"], SOURCE)
        self.assertEqual(raw["source_wake"]["version"], 1)
        self.assertEqual(len(raw["source_wake"]["receipts"]), 1)

    def test_real_return_record_identities_for_both_providers(self) -> None:
        records = [self._record("opencode", 1), self._record("codex", 2)]
        for record in records:
            self.journal.intake(
                record.provider,
                record.source_task_id,
                record.completion_id,
                record.binding_generation,
            )
        for record in records:
            result = self.journal.update_source_wake(
                SOURCE,
                "intake_receipt",
                {
                    "provider": record.provider,
                    "completion_id": record.completion_id,
                    "binding_generation": record.binding_generation,
                    "job_id": record.job_id,
                    "workspace": r"C:\Demo\PetCrew",
                    "session": "ses_real",
                },
                create=True,
            )
            self.assertTrue(result["accepted"])
            self.assertEqual(
                result["receipt"],
                "|".join(
                    [
                        record.provider,
                        record.completion_id,
                        GEN,
                        record.job_id,
                    ]
                ),
            )
        snapshot = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(
            {row["provider"] for row in snapshot["receipts"]},
            {"opencode", "codex"},
        )
        self.assertEqual(
            {row["job_id"] for row in snapshot["receipts"]},
            {record.job_id for record in records},
        )
        reloaded = journal_module.ReturnJournal()
        again = reloaded.source_wake_snapshot(SOURCE)
        self.assertEqual(again["receipts"], snapshot["receipts"])
        self.assertEqual(len(reloaded.get_active_for_source(SOURCE)), 2)
        self.assertEqual(
            {record.job_id for record in records},
            {r.job_id for r in reloaded.get_active_for_source(SOURCE)},
        )

    def test_legacy_fields_records_status_and_drain_survive_wake_updates(
        self,
    ) -> None:
        record = self._record("opencode", 3)
        self._write_payload(
            SOURCE,
            self._legacy_payload(
                SOURCE,
                [record],
                pending_drain=[record.job_id],
                status_outbox=[{"sequence": 2, "event": "legacy"}],
                next_sequence=12,
            ),
        )
        before = self._raw(SOURCE)
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        self.journal.update_source_wake(SOURCE, "prepare_notice")
        raw = self._raw(SOURCE)
        self.assertEqual(raw["records"], before["records"])
        self.assertEqual(raw["status_outbox"], before["status_outbox"])
        self.assertEqual(raw["pending_drain"], before["pending_drain"])
        self.assertEqual(raw["next_sequence"], before["next_sequence"])
        self.assertEqual(raw["source_key"], before["source_key"])
        self.assertEqual(raw["schema_version"], before["schema_version"])
        self.assertEqual(len(raw["source_wake"]["notices"]), 1)
        loaded = journal_module.SourceJournal.load(
            journal_module._source_key(SOURCE)
        )
        self.assertEqual(len(loaded.records), 1)
        self.assertEqual(loaded.records[0].job_id, record.job_id)
        self.assertIsNotNone(loaded.source_wake)

    def test_planned_notice_survives_cached_mutations_as_prepared(self) -> None:
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.assertIsNotNone(plan)
        key = journal_module._source_key(SOURCE)
        cached = self.journal._get_journal(key).source_wake
        self.assertIsNotNone(cached)
        for index in range(2, 7):
            result = self.journal.update_source_wake(
                SOURCE, "intake_receipt", receipt(index)
            )
            self.assertTrue(result["accepted"])
            self.assertIs(self.journal._get_journal(key).source_wake, cached)
        status = self.journal.update_source_wake(SOURCE, "status")
        self.assertEqual(status["notice"]["queue_state"], "prepared")
        snapshot = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(len(snapshot["notices"]), 1)
        self.assertEqual(snapshot["notices"][0]["queue_state"], "prepared")
        self.assertEqual(snapshot["notices"][0]["notice_id"], plan["notice_id"])
        self.assertEqual(len(snapshot["receipts"]), 6)
        raw = self._raw(SOURCE)
        self.assertEqual(len(raw["source_wake"]["notices"]), 1)
        self.assertEqual(raw["source_wake"]["notices"][0]["queue_state"], "prepared")
        self.assertEqual(
            raw["source_wake"]["notices"][0]["notice_id"], plan["notice_id"]
        )

    def test_fresh_reload_applies_prepared_to_uncertain_with_zero_second_plan(
        self,
    ) -> None:
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.assertEqual(self._raw(SOURCE)["source_wake"]["notices"][0]["queue_state"], "prepared")
        fresh = journal_module.ReturnJournal()
        snapshot = fresh.source_wake_snapshot(SOURCE)
        self.assertEqual(snapshot["notices"][0]["queue_state"], "uncertain")
        self.assertEqual(snapshot["notices"][0]["notice_id"], plan["notice_id"])
        baseline = self._bytes(SOURCE)
        with mock.patch.object(
            journal_module,
            "_atomic_json_write",
            wraps=journal_module._atomic_json_write,
        ) as writer:
            self.assertIsNone(fresh.update_source_wake(SOURCE, "prepare_notice"))
            self.assertEqual(
                fresh.source_wake_snapshot(SOURCE)["notices"][0]["queue_state"],
                "uncertain",
            )
            self.assertEqual(writer.call_count, 0)
        self.assertEqual(self._bytes(SOURCE), baseline)
        self.assertEqual(
            fresh.update_source_wake(SOURCE, "status")["notice"]["queue_state"],
            "uncertain",
        )
        fresh.update_source_wake(SOURCE, "intake_receipt", receipt(9))
        raw = self._raw(SOURCE)
        self.assertEqual(len(raw["source_wake"]["notices"]), 1)
        self.assertEqual(raw["source_wake"]["notices"][0]["queue_state"], "uncertain")

    def test_queued_notice_reload_retains_queue_uuid(self) -> None:
        queue_id = "01a00000-0000-7000-8000-a78001523291"
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        recorded = self.journal.update_source_wake(
            SOURCE,
            "record_submission",
            plan["notice_id"],
            outcome="queued",
            queue_message_id=queue_id,
        )
        self.assertEqual(recorded["queue_state"], "queued")
        self.assertEqual(
            self._raw(SOURCE)["source_wake"]["notices"][0]["queue_message_id"],
            queue_id,
        )
        fresh = journal_module.ReturnJournal()
        snapshot = fresh.source_wake_snapshot(SOURCE)
        self.assertEqual(snapshot["notices"][0]["queue_state"], "queued")
        self.assertEqual(snapshot["notices"][0]["queue_message_id"], queue_id)
        self.assertIsNone(fresh.update_source_wake(SOURCE, "prepare_notice"))
        self.assertEqual(
            fresh.source_wake_snapshot(SOURCE)["notices"][0]["queue_message_id"],
            queue_id,
        )

    def test_status_reads_and_duplicate_intake_write_nothing(self) -> None:
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        baseline = self._bytes(SOURCE)
        with mock.patch.object(
            journal_module,
            "_atomic_json_write",
            wraps=journal_module._atomic_json_write,
        ) as writer:
            for _ in range(3):
                status = self.journal.update_source_wake(SOURCE, "status")
                self.assertEqual(status["pending_count"], 1)
            duplicate = self.journal.update_source_wake(
                SOURCE, "intake_receipt", receipt(1)
            )
            self.assertTrue(duplicate["duplicate"])
            self.assertFalse(duplicate["accepted"])
            self.journal.source_wake_snapshot(SOURCE)
            self.assertEqual(writer.call_count, 0)
        self.assertEqual(self._bytes(SOURCE), baseline)

    def test_snapshot_and_result_mutation_cannot_change_journal(self) -> None:
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        baseline = self._bytes(SOURCE)
        snapshot = self.journal.source_wake_snapshot(SOURCE)
        snapshot["source_id"] = OTHER_SOURCE
        snapshot["receipts"][0]["job_id"] = "mutated-job"
        snapshot["receipts"].append(dict(snapshot["receipts"][0]))
        plan["receipts"][0]["job_id"] = "mutated-plan"
        plan["receipts"].append({"provider": "opencode"})
        with mock.patch.object(
            journal_module,
            "_atomic_json_write",
            wraps=journal_module._atomic_json_write,
        ) as writer:
            self.assertEqual(self.journal.update_source_wake(SOURCE, "status")["pending_count"], 1)
            self.assertEqual(writer.call_count, 0)
        self.assertEqual(self._bytes(SOURCE), baseline)
        fresh = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(fresh["source_id"], SOURCE)
        self.assertNotIn("mutated", json.dumps(fresh))
        self.assertEqual(len(fresh["receipts"]), 1)
        self.assertEqual(
            fresh["notices"][0]["receipts"],
            [
                "|".join(
                    [
                        receipt(1)["provider"],
                        receipt(1)["completion_id"],
                        GEN,
                        receipt(1)["job_id"],
                    ]
                )
            ],
        )

    def test_foreign_source_key_and_malformed_payload_fail_without_writes(
        self,
    ) -> None:
        record = self._record("opencode", 1)
        base = self._legacy_payload(SOURCE, [record])

        malformed = dict(base)
        malformed["source_wake"] = {"version": 1, "source_id": SOURCE}
        original = self._write_payload(SOURCE, malformed)
        with self.assertRaises(RuntimeError) as invalid:
            journal_module.SourceJournal.load(journal_module._source_key(SOURCE))
        self.assertIn("source_wake_invalid", str(invalid.exception))
        self.assertEqual(self._bytes(SOURCE), original)

        integer_generation = dict(base)
        integer_generation["source_wake"] = {
            "version": 1,
            "source_id": SOURCE,
            "seq": 0,
            "receipts": [
                {
                    **receipt(1),
                    "binding_generation": 1,
                    "seq": 1,
                    "state": "pending",
                    "notice_id": None,
                    "observed_in": None,
                    "noticed": False,
                }
            ],
            "notices": [],
            "terminal_tokens": [],
        }
        original = self._write_payload(SOURCE, integer_generation)
        with self.assertRaises(RuntimeError) as invalid:
            journal_module.SourceJournal.load(journal_module._source_key(SOURCE))
        self.assertIn("source_wake_invalid", str(invalid.exception))
        self.assertEqual(self._bytes(SOURCE), original)

        foreign_state = dict(base)
        foreign_state["source_wake"] = {
            "version": 1,
            "source_id": OTHER_SOURCE,
            "seq": 0,
            "receipts": [],
            "notices": [],
            "terminal_tokens": [],
        }
        original = self._write_payload(SOURCE, foreign_state)
        with self.assertRaises(RuntimeError) as foreign:
            journal_module.SourceJournal.load(journal_module._source_key(SOURCE))
        self.assertIn("source_wake_identity_mismatch", str(foreign.exception))
        self.assertEqual(self._bytes(SOURCE), original)

        foreign_record = dict(base)
        foreign_record["records"] = [
            journal_module.ReturnRecord(
                "codex",
                OTHER_SOURCE,
                "completion:" + "d" * 64,
                GEN,
            ).to_dict()
        ]
        foreign_record["source_wake"] = {
            "version": 1,
            "source_id": SOURCE,
            "seq": 0,
            "receipts": [],
            "notices": [],
            "terminal_tokens": [],
        }
        original = self._write_payload(SOURCE, foreign_record)
        with self.assertRaises(RuntimeError) as mismatch:
            journal_module.SourceJournal.load(journal_module._source_key(SOURCE))
        self.assertIn("source_wake_identity_mismatch", str(mismatch.exception))
        self.assertEqual(self._bytes(SOURCE), original)

        with mock.patch.object(
            journal_module,
            "_atomic_json_write",
            wraps=journal_module._atomic_json_write,
        ) as writer:
            with self.assertRaises(RuntimeError):
                self.journal.source_wake_snapshot(SOURCE)
            with self.assertRaises(RuntimeError):
                self.journal.update_source_wake(
                    SOURCE, "status", create=True
                )
            self.assertEqual(writer.call_count, 0)

        other_baseline = self._bytes(OTHER_SOURCE)
        self.assertIsNone(self.journal.source_wake_snapshot(OTHER_SOURCE))
        self.assertEqual(self._bytes(OTHER_SOURCE), other_baseline)

    def test_invalid_source_or_operation_creates_no_state_or_file(self) -> None:
        with self.assertRaises(SourceWakeValueError):
            self.journal.update_source_wake(
                "not-a-uuid", "status", create=True
            )
        with self.assertRaises(SourceWakeValueError):
            self.journal.source_wake_snapshot("not-a-uuid")
        for operation in ("to_dict", "__class__", "", "status "):
            with self.subTest(operation=operation):
                with self.assertRaises(ValueError):
                    self.journal.update_source_wake(
                        SOURCE, operation, create=True
                    )
        with self.assertRaises(ValueError):
            self.journal.update_source_wake(SOURCE, ["status"], create=True)
        self.assertFalse(self._path(SOURCE).exists())
        self.assertIsNone(self.journal.source_wake_snapshot(SOURCE))

    def test_engine_exception_restores_cached_state(self) -> None:
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        baseline = self._bytes(SOURCE)
        with self.assertRaises(SourceWakeValueError):
            self.journal.update_source_wake(
                SOURCE,
                "intake_receipt",
                {**receipt(2), "binding_generation": 1},
            )
        snapshot = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(len(snapshot["receipts"]), 1)
        self.assertEqual(snapshot["receipts"][0]["job_id"], receipt(1)["job_id"])
        self.assertEqual(self._bytes(SOURCE), baseline)

        second = OTHER_SOURCE
        with self.assertRaises(SourceWakeValueError):
            self.journal.update_source_wake(
                second, "intake_receipt", {"provider": "opencode"}, create=True
            )
        self.assertIsNone(self.journal.source_wake_snapshot(second))
        self.assertFalse(self._path(second).exists())

    def test_atomic_write_failure_restores_cached_state(self) -> None:
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        baseline = self._bytes(SOURCE)
        with mock.patch.object(
            journal_module,
            "_atomic_json_write",
            side_effect=OSError("disk full"),
        ):
            with self.assertRaises(OSError):
                self.journal.update_source_wake(
                    SOURCE, "intake_receipt", receipt(3)
                )
        snapshot = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(len(snapshot["receipts"]), 1)
        self.assertEqual(self._bytes(SOURCE), baseline)
        accepted = self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(3)
        )
        self.assertTrue(accepted["accepted"])
        self.assertEqual(len(self._raw(SOURCE)["source_wake"]["receipts"]), 2)

        fresh_source = OTHER_SOURCE
        with mock.patch.object(
            journal_module,
            "_atomic_json_write",
            side_effect=OSError("disk full"),
        ):
            with self.assertRaises(OSError):
                self.journal.update_source_wake(
                    fresh_source, "intake_receipt", receipt(1), create=True
                )
        self.assertIsNone(self.journal.source_wake_snapshot(fresh_source))
        self.assertFalse(self._path(fresh_source).exists())

    def test_concurrent_intakes_then_prepare_create_exactly_one_notice(self) -> None:
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(0), create=True
        )

        def intake(index: int) -> dict:
            return self.journal.update_source_wake(
                SOURCE, "intake_receipt", receipt(index + 1)
            )

        with ThreadPoolExecutor(max_workers=2) as pool:
            results = list(pool.map(intake, range(6)))
        self.assertTrue(all(result["accepted"] for result in results))

        def prepare(_) -> dict | None:
            return self.journal.update_source_wake(SOURCE, "prepare_notice")

        with ThreadPoolExecutor(max_workers=2) as pool:
            plans = list(pool.map(prepare, range(2)))
        self.assertEqual(len([plan for plan in plans if plan is not None]), 1)
        snapshot = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(len(snapshot["notices"]), 1)
        self.assertEqual(len(snapshot["receipts"]), 7)
        raw = self._raw(SOURCE)
        self.assertEqual(len(raw["source_wake"]["notices"]), 1)
        self.assertEqual(len(raw["source_wake"]["receipts"]), 7)
        self.assertEqual(raw["source_wake"]["notices"][0]["queue_state"], "prepared")

    def test_two_sources_keep_independent_wake_state(self) -> None:
        first = self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        self.assertTrue(first["accepted"])
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.assertIsNotNone(plan)
        second = self.journal.update_source_wake(
            OTHER_SOURCE, "intake_receipt", receipt(2), create=True
        )
        self.assertTrue(second["accepted"])
        right_plan = self.journal.update_source_wake(OTHER_SOURCE, "prepare_notice")
        self.assertIsNotNone(right_plan)
        self.assertNotEqual(right_plan["notice_id"], plan["notice_id"])
        self.assertEqual(right_plan["receipts"][0]["job_id"], receipt(2)["job_id"])
        left = self.journal.source_wake_snapshot(SOURCE)
        right = self.journal.source_wake_snapshot(OTHER_SOURCE)
        self.assertEqual(len(left["notices"]), 1)
        self.assertEqual(len(right["notices"]), 1)
        self.assertNotEqual(
            left["notices"][0]["notice_id"], right["notices"][0]["notice_id"]
        )
        self.assertEqual(right["source_id"], OTHER_SOURCE)
        self.assertEqual(right["notices"][0]["source_id"], OTHER_SOURCE)
        self.assertNotEqual(self._path(SOURCE), self._path(OTHER_SOURCE))
        self.assertEqual(len(self._raw(SOURCE)["source_wake"]["receipts"]), 1)
        self.assertEqual(len(self._raw(OTHER_SOURCE)["source_wake"]["receipts"]), 1)
        fresh = journal_module.ReturnJournal()
        self.assertEqual(len(fresh.source_wake_snapshot(SOURCE)["notices"]), 1)
        self.assertEqual(len(fresh.source_wake_snapshot(OTHER_SOURCE)["notices"]), 1)


    def test_engine_error_keeps_prepared_intent_in_cache_and_file(self) -> None:
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.assertIsNotNone(plan)
        before = self.journal.source_wake_snapshot(SOURCE)
        baseline = self._bytes(SOURCE)
        self.assertEqual(before["notices"][0]["queue_state"], "prepared")
        with self.assertRaises(SourceWakeValueError):
            self.journal.update_source_wake(
                SOURCE, "intake_receipt", dict(receipt(2), provider="foreign")
            )
        after = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(after, before)
        self.assertEqual(after["notices"][0]["queue_state"], "prepared")
        self.assertEqual(after["notices"][0]["notice_id"], plan["notice_id"])
        self.assertEqual(self._bytes(SOURCE), baseline)
        raw = self._raw(SOURCE)
        self.assertEqual(raw["source_wake"]["notices"][0]["queue_state"], "prepared")
        self.assertEqual(len(raw["source_wake"]["receipts"]), 1)
        fresh = journal_module.ReturnJournal()
        reloaded = fresh.source_wake_snapshot(SOURCE)
        self.assertEqual(reloaded["notices"][0]["queue_state"], "uncertain")
        self.assertEqual(self._bytes(SOURCE), baseline)
        self.assertEqual(
            self._raw(SOURCE)["source_wake"]["notices"][0]["queue_state"],
            "prepared",
        )

    def test_atomic_write_error_keeps_prepared_intent_in_cache_and_file(
        self,
    ) -> None:
        self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(1), create=True
        )
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.assertIsNotNone(plan)
        before = self.journal.source_wake_snapshot(SOURCE)
        baseline = self._bytes(SOURCE)
        self.assertEqual(before["notices"][0]["queue_state"], "prepared")
        with mock.patch.object(
            journal_module,
            "_atomic_json_write",
            side_effect=OSError("fixture-write-failure"),
        ):
            with self.assertRaises(OSError):
                self.journal.update_source_wake(
                    SOURCE, "intake_receipt", receipt(3)
                )
        after = self.journal.source_wake_snapshot(SOURCE)
        self.assertEqual(after, before)
        self.assertEqual(after["notices"][0]["queue_state"], "prepared")
        self.assertEqual(after["notices"][0]["notice_id"], plan["notice_id"])
        self.assertEqual(len(after["receipts"]), 1)
        self.assertEqual(self._bytes(SOURCE), baseline)
        raw = self._raw(SOURCE)
        self.assertEqual(raw["source_wake"]["notices"][0]["queue_state"], "prepared")
        self.assertEqual(len(raw["source_wake"]["receipts"]), 1)
        fresh = journal_module.ReturnJournal()
        self.assertEqual(
            fresh.source_wake_snapshot(SOURCE)["notices"][0]["queue_state"],
            "uncertain",
        )
        self.assertEqual(self._bytes(SOURCE), baseline)
        accepted = self.journal.update_source_wake(
            SOURCE, "intake_receipt", receipt(3)
        )
        self.assertTrue(accepted["accepted"])
        recovered = self._raw(SOURCE)
        self.assertEqual(recovered["source_wake"]["notices"][0]["queue_state"], "prepared")
        self.assertEqual(len(recovered["source_wake"]["receipts"]), 2)


if __name__ == "__main__":
    unittest.main()
