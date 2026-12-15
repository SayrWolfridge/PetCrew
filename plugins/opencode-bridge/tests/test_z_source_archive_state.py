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
import return_journal
from source_wake import SourceWakeState, SourceWakeValueError

SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
GEN = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
EVIDENCE = "a" * 64
TOKEN = "b" * 64
TIME = "2026-11-08T17:45:00Z"


def item(i: int, generation: str = GEN, reason: str = "historical_failed") -> dict:
    return {
        "provider": "opencode",
        "completion_id": "completion:" + f"{i:064x}",
        "binding_generation": generation,
        "job_id": f"job-{i}",
        "reason": reason,
    }


def prepared(count: int = 1) -> tuple[SourceWakeState, list[dict]]:
    state = SourceWakeState.create(SOURCE)
    identities = [item(i) for i in range(count)]
    for identity in identities:
        state.intake_receipt(SOURCE, {key: identity[key] for key in identity if key != "reason"})
    plan = state.prepare_notice(SOURCE)
    state.list_pending(SOURCE)
    state.consume_notice(SOURCE, plan["notice_id"])
    state.source_terminal(SOURCE, "terminal-close")
    return state, identities


class ArchiveStateTests(unittest.TestCase):
    def archive(self, state: SourceWakeState, identities: list[dict]) -> dict:
        return state.archive_receipts(
            SOURCE, identities, evidence_sha256=EVIDENCE,
            token_sha256=TOKEN, archived_at=TIME,
        )

    def test_exact_batch_duplicate_and_reload(self) -> None:
        state, identities = prepared(2)
        before = state.to_dict()
        result = self.archive(state, identities)
        self.assertEqual(result, {"archived": True, "duplicate": False, "count": 2})
        self.assertEqual(state.list_pending(SOURCE)["count"], 0)
        rows = state.to_dict()["receipts"]
        self.assertEqual([r["archive"]["reason"] for r in rows], ["historical_failed"] * 2)
        self.assertEqual([r["observed_in"] for r in rows], [before["notices"][0]["notice_id"]] * 2)
        reloaded = SourceWakeState.from_json(state.to_json())
        self.assertEqual(reloaded.to_dict(), state.to_dict())
        self.assertEqual(self.archive(reloaded, identities), {"archived": True, "duplicate": True, "count": 2})

    def test_validation_is_atomic_and_other_generation_is_distinct(self) -> None:
        state, identities = prepared(2)
        other_generation = item(8, generation="another-generation")
        state.intake_receipt(SOURCE, {key: other_generation[key] for key in other_generation if key != "reason"})
        baseline = state.to_dict()
        invalid_batches = [
            [identities[0], {**identities[1], "job_id": "foreign"}],
            [identities[0], identities[0]],
            [{**identities[0], "binding_generation": "foreign-generation"}],
            [{**identities[0], "job_id": "foreign-job"}],
            [{**identities[0], "extra": True}],
            [{**identities[0], "reason": "success"}],
        ]
        for batch in invalid_batches:
            with self.subTest(batch=batch), self.assertRaises(SourceWakeValueError):
                self.archive(state, batch)
            self.assertEqual(state.to_dict(), baseline)
        result = self.archive(state, [identities[0]])
        self.assertTrue(result["archived"])
        self.assertEqual(state.to_dict()["receipts"][2]["state"], "pending")

    def test_unobserved_open_notice_and_acknowledged_are_rejected(self) -> None:
        state = SourceWakeState.create(SOURCE)
        identity = item(7)
        raw = {key: value for key, value in identity.items() if key != "reason"}
        state.intake_receipt(SOURCE, raw)
        with self.assertRaises(SourceWakeValueError):
            self.archive(state, [identity])
        plan = state.prepare_notice(SOURCE)
        with self.assertRaises(SourceWakeValueError):
            self.archive(state, [identity])
        state.list_pending(SOURCE)
        state.consume_notice(SOURCE, plan["notice_id"])
        state.acknowledge_receipt(SOURCE, raw, verified=True)
        state.source_terminal(SOURCE, "close")
        with self.assertRaises(SourceWakeValueError):
            self.archive(state, [identity])

    def test_old_rows_serialize_without_archive_and_archived_cannot_be_pruned(self) -> None:
        state, identities = prepared()
        self.archive(state, identities)
        self.assertEqual(state.prune_acknowledged(SOURCE, []), {"removed_count": 0})
        raw = state.to_dict()
        legacy_row = {k: v for k, v in raw["receipts"][0].items() if k != "archive"}
        legacy_row["state"] = "pending"
        plain = SourceWakeState.from_dict({**raw, "receipts": [legacy_row]}).to_dict()
        self.assertNotIn("archive", plain["receipts"][0])

    def test_journal_persist_failure_restores_state_and_archive_protects_record(self) -> None:
        temp = tempfile.mkdtemp()
        patch = mock.patch.dict(os.environ, {"LOCALAPPDATA": temp})
        patch.start()
        try:
            journal = return_journal.ReturnJournal()
            state, identities = prepared()
            # Install the same valid wake state through the normal durable path.
            for identity in identities:
                journal.update_source_wake(SOURCE, "intake_receipt", {
                    key: identity[key] for key in identity if key != "reason"
                }, create=True)
            plan = journal.update_source_wake(SOURCE, "prepare_notice")
            journal.update_source_wake(SOURCE, "list_pending")
            journal.update_source_wake(SOURCE, "consume_notice", plan["notice_id"])
            journal.update_source_wake(SOURCE, "source_terminal", "close")
            baseline = journal.source_wake_snapshot(SOURCE)
            with mock.patch.object(return_journal, "_atomic_json_write", side_effect=OSError("disk full")):
                with self.assertRaises(OSError):
                    journal.update_source_wake(
                        SOURCE, "archive_receipts", identities,
                        evidence_sha256=EVIDENCE, token_sha256=TOKEN, archived_at=TIME,
                    )
            self.assertEqual(journal.source_wake_snapshot(SOURCE), baseline)
            archived = journal.update_source_wake(
                SOURCE, "archive_receipts", identities,
                evidence_sha256=EVIDENCE, token_sha256=TOKEN, archived_at=TIME,
            )
            self.assertFalse(archived["duplicate"])
            # Retention's protected set includes archived jobs.
            source = journal._get_journal(return_journal._source_key(SOURCE))
            self.assertIn(identities[0]["job_id"], source._wake_pending_jobs())
            path = return_journal._journal_path(return_journal._source_key(SOURCE))
            self.assertEqual(json.loads(path.read_text(encoding="utf-8"))["source_wake"]["receipts"][0]["state"], "archived")
        finally:
            patch.stop()
            shutil.rmtree(temp, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
