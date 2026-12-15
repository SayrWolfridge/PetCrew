from __future__ import annotations

import importlib
import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))
import return_journal
from source_wake import SourceWakeState


SOURCE = "01a00000-0000-7000-8000-dc670399ebf7"
COMPLETION = "completion:" + "a" * 64
GENERATION = "generation-one"


class PickupAtomicAcceptTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.env = mock.patch.dict(os.environ, {"LOCALAPPDATA": self.tmp.name})
        self.env.start()
        self.addCleanup(self.env.stop)
        self.module = importlib.reload(return_journal)
        self.journal = self.module.ReturnJournal()
        self.record = self.journal.intake(
            "opencode", SOURCE, COMPLETION, GENERATION,
            cursor=1, terminal_phase="completed", workspace=self.tmp.name,
            session_id="session:" + "b" * 64, opencode_session_id="ses_exact",
            codex_thread_id=SOURCE,
        )
        self.record.claimed = True
        self.record.lifecycle = self.module.FINISHED
        self.record.terminal_evidence = "monitor_pickup_ready"
        self.record.bookkeeping_closed = True
        self.source = self.journal._get_journal(self.record.source_key)
        self.source._persist()
        self.lock = threading.RLock()
        self.validate = mock.Mock(return_value=True)

    def enroll_observed(self):
        state = SourceWakeState.create(SOURCE)
        receipt = dict(provider="opencode", completion_id=COMPLETION,
                       binding_generation=GENERATION, job_id=self.record.job_id,
                       workspace=self.tmp.name, session=self.record.session_id)
        state.intake_receipt(SOURCE, receipt)
        plan = state.prepare_notice(SOURCE)
        self.assertIsNotNone(plan)
        state.consume_notice(SOURCE, plan["notice_id"])
        state.list_pending(SOURCE)
        self.source.source_wake = state
        self.source._persist()

    def accept(self):
        return self.journal.accept_pickup_receipt(
            SOURCE, self.record.job_id, binding_lock=lambda _record: self.lock,
            validate=self.validate,
        )

    def test_canonical_and_observed_wake_acceptance_are_one_persist(self):
        self.enroll_observed()
        original = self.source._persist
        with mock.patch.object(self.source, "_persist", wraps=original) as persist:
            result = self.accept()
        self.assertEqual(persist.call_count, 1)
        self.assertTrue(result["accepted"])
        self.assertTrue(result["wake_acknowledged"])
        self.assertEqual(self.record.terminal_evidence, "source_pickup_accepted")
        self.assertEqual(self.source.source_wake.to_dict()["receipts"][0]["state"], "acknowledged")
        before = self.module._journal_path(self.record.source_key).read_bytes()
        self.assertTrue(self.accept()["already_accepted"])
        self.assertEqual(before, self.module._journal_path(self.record.source_key).read_bytes())

    def test_binding_lock_remains_held_through_validation_and_persist(self):
        held = {"value": False}
        class BindingLock:
            def __enter__(self):
                held["value"] = True
            def __exit__(self, *_args):
                held["value"] = False
        def validate(_record):
            self.assertTrue(held["value"])
            return True
        original = self.source._persist
        def persist():
            self.assertTrue(held["value"])
            original()
        with mock.patch.object(self.source, "_persist", side_effect=persist):
            result = self.journal.accept_pickup_receipt(
                SOURCE, self.record.job_id,
                binding_lock=lambda _record: BindingLock(), validate=validate,
            )
        self.assertTrue(result["accepted"])
        self.assertFalse(held["value"])

    def test_unobserved_notice_rejects_without_mutation(self):
        state = SourceWakeState.create(SOURCE)
        state.intake_receipt(SOURCE, dict(provider="opencode", completion_id=COMPLETION,
            binding_generation=GENERATION, job_id=self.record.job_id))
        plan = state.prepare_notice(SOURCE)
        state.consume_notice(SOURCE, plan["notice_id"])
        self.source.source_wake = state
        self.source._persist()
        before = self.module._journal_path(self.record.source_key).read_bytes()
        with self.assertRaisesRegex(RuntimeError, "not_observed"):
            self.accept()
        self.assertEqual(self.record.terminal_evidence, "monitor_pickup_ready")
        self.assertEqual(self.source.source_wake.to_dict()["receipts"][0]["state"], "pending")
        self.assertEqual(before, self.module._journal_path(self.record.source_key).read_bytes())

    def test_one_sided_wake_identity_gap_rejects_without_mutation(self):
        self.enroll_observed()
        self.source.source_wake._receipts[0]["job_id"] = "c" * 64
        self.source._persist()
        before = self.module._journal_path(self.record.source_key).read_bytes()
        with self.assertRaisesRegex(RuntimeError, "integrity_error"):
            self.accept()
        self.assertEqual(self.record.terminal_evidence, "monitor_pickup_ready")
        self.assertEqual(before, self.module._journal_path(self.record.source_key).read_bytes())

    def test_both_wal_failure_positions_restore_memory_and_file(self):
        self.enroll_observed()
        path = self.module._journal_path(self.record.source_key)
        before = path.read_bytes()
        for after_write in (False, True):
            with self.subTest(after_write=after_write):
                original = self.source._persist
                def fail():
                    if after_write:
                        original()
                    raise OSError("fixture WAL failure")
                with mock.patch.object(self.source, "_persist", side_effect=fail):
                    with self.assertRaisesRegex(OSError, "fixture WAL failure"):
                        self.accept()
                self.assertEqual(self.record.terminal_evidence, "monitor_pickup_ready")
                self.assertEqual(self.source.source_wake.to_dict()["receipts"][0]["state"], "pending")
                self.assertEqual(path.read_bytes(), before)

    def test_uncertain_and_forged_provider_validation_fail_before_write(self):
        self.record.lifecycle = self.module.UNCERTAIN
        before = self.module._journal_path(self.record.source_key).read_bytes()
        with self.assertRaisesRegex(RuntimeError, "ineligible"):
            self.accept()
        self.record.lifecycle = self.module.FINISHED
        self.validate.return_value = False
        with self.assertRaisesRegex(RuntimeError, "binding_or_token_stale"):
            self.accept()
        self.assertEqual(before, self.module._journal_path(self.record.source_key).read_bytes())


if __name__ == "__main__":
    unittest.main()
