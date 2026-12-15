from __future__ import annotations

import hashlib
import json
import os
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock


SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))

import return_journal as journal_module
from source_pickup import SourcePickup


SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
OTHER_SOURCE = "6f1c3e4a-2b7d-4c9e-8a5f-0d1e2f3a4b5c"
GEN = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"


def completion(index: int) -> str:
    return "completion:" + format(index, "064x")


class FakeProviders:
    def __init__(self) -> None:
        self.valid = True
        self.calls = 0

    def validate(self, record) -> bool:
        self.calls += 1
        return self.valid


class SourcePickupTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.env = mock.patch.dict(os.environ, {"LOCALAPPDATA": self.temp.name})
        self.env.start()
        self.journal = journal_module.ReturnJournal()
        self.providers = FakeProviders()
        self.pickup = SourcePickup(
            "test-install-secret", journal=self.journal, providers=self.providers
        )

    def tearDown(self) -> None:
        self.env.stop()
        self.temp.cleanup()

    def _record(self, index: int, *, provider: str = "opencode", source: str = SOURCE):
        record = self.journal.intake(
            provider,
            source,
            completion(index),
            GEN,
            cursor=index + 1,
            terminal_phase="completed",
            workspace=rf"C:\fixture\{index}",
            session_id=f"ses_fixture_{index}",
            opencode_session_id=f"ses_opaque_{index}" if provider == "opencode" else "",
            codex_thread_id=source,
        )
        self.journal.transition(record.job_id, journal_module.WAITING)
        self.journal.transition(
            record.job_id,
            journal_module.FINISHED,
            terminal_evidence="monitor_pickup_ready",
        )
        self.journal.mark_bookkeeping(record.job_id, claimed=True, closed=True)
        self.journal.update_source_wake(
            source,
            "intake_receipt",
            {
                "provider": provider,
                "completion_id": record.completion_id,
                "binding_generation": record.binding_generation,
                "job_id": record.job_id,
                "workspace": record.workspace,
                "session": record.session_id,
            },
            create=self.journal.source_wake_snapshot(source) is None,
        )
        return record

    def _notice(self, *, uncertain: bool = True, source: str = SOURCE):
        plan = self.journal.update_source_wake(source, "prepare_notice")
        self.assertIsNotNone(plan)
        if uncertain:
            self.journal.update_source_wake(
                source, "record_submission", plan["notice_id"], outcome="uncertain"
            )
        self.pickup.consume_notice(source, plan["notice_id"])
        return plan

    def _bytes(self, source: str = SOURCE) -> bytes:
        path = journal_module.journal_dir() / f"{journal_module._source_key(source)}.json"
        return path.read_bytes()

    def test_constructor_and_legacy_list_have_no_enrollment_or_profile_lookup(self) -> None:
        with mock.patch.object(journal_module, "journal_dir", side_effect=AssertionError("profile read")):
            fresh = SourcePickup("secret", journal=self.journal, providers=self.providers)
        self.assertIsNotNone(fresh)

        legacy = self._record(1)
        # Remove wake state in the fixture journal, retaining the canonical row.
        with self.journal._lock:
            source = self.journal._get_journal(legacy.source_key)
            source.source_wake = None
            source._persist()
        before = self._bytes()
        self.assertEqual(fresh.list_returns(SOURCE), {
            "source_thread_id": SOURCE, "notice": None, "returns": [],
            "continuation": __import__("notice_continuation").continuation_guard()
        })
        self.assertEqual(self._bytes(), before)
        self.assertEqual(self.journal.source_wake_snapshot(SOURCE), None)

    def test_source_wide_list_includes_all_providers_and_independent_projection(self) -> None:
        one = self._record(1)
        two = self._record(2, provider="codex")
        plan = self._notice(uncertain=True)
        before = self._bytes()

        result = self.pickup.list_returns(SOURCE)

        self.assertEqual({row["job_id"] for row in result["returns"]}, {one.job_id, two.job_id})
        self.assertEqual({row["provider"] for row in result["returns"]}, {"opencode", "codex"})
        self.assertTrue(all(row["read_eligible"] for row in result["returns"]))
        self.assertEqual(result["notice"]["notice_id"], plan["notice_id"])
        self.assertEqual(len(result["resolution_token"]), 64)
        self.assertEqual(result["resolution_snapshot"]["members"], sorted(plan["receipts"][i]["provider"] + "|" + plan["receipts"][i]["completion_id"] + "|" + plan["receipts"][i]["binding_generation"] + "|" + plan["receipts"][i]["job_id"] for i in range(2)))
        result["returns"][0]["workspace"] = "mutated"
        result["resolution_snapshot"]["members"].clear()
        self.assertEqual(self.journal.source_wake_snapshot(SOURCE)["receipts"][0]["state"], "pending")
        self.assertNotEqual(self._bytes(), before)  # list's explicit observation is persisted

    def test_uncertain_notice_resolution_admits_exact_unobserved_delta_once(self) -> None:
        old = self._record(1)
        old_notice = self._notice(uncertain=True)
        token = self.pickup.list_returns(SOURCE)["resolution_token"]
        fresh = self._record(2, provider="codex")
        callbacks = []

        def planner(source_id: str):
            callbacks.append(source_id)
            plan = self.journal.update_source_wake(source_id, "prepare_notice")
            return {
                "fresh_delta_count": plan["count"] if plan else 0,
                "notice_id": plan["notice_id"] if plan else None,
            }

        pickup = SourcePickup(
            "test-install-secret", journal=self.journal,
            providers=self.providers, on_manual_resolution=planner,
        )
        resolved = pickup.resolve_notice(SOURCE, old_notice["notice_id"], token)
        self.assertTrue(resolved["resolved"])
        self.assertFalse(resolved["duplicate"])
        self.assertEqual(resolved["fresh_delta_count"], 1)
        self.assertEqual(callbacks, [SOURCE])
        wake = self.journal.source_wake_snapshot(SOURCE)
        old_row = next(row for row in wake["receipts"] if row["job_id"] == old.job_id)
        fresh_row = next(row for row in wake["receipts"] if row["job_id"] == fresh.job_id)
        self.assertEqual(old_row["state"], "pending")
        self.assertEqual(fresh_row["notice_id"], resolved["new_notice_id"])
        self.assertEqual(wake["notices"][-1]["queue_state"], "prepared")

        before = self._bytes()
        replay = pickup.resolve_notice(SOURCE, old_notice["notice_id"], token)
        self.assertTrue(replay["duplicate"])
        self.assertEqual(callbacks, [SOURCE])
        self.assertEqual(self._bytes(), before)

    def test_second_listing_observes_late_receipt_and_invalidates_old_cas(self) -> None:
        self._record(1)
        notice = self._notice(uncertain=True)
        first = self.pickup.list_returns(SOURCE)
        late = self._record(2)
        self.assertIsNotNone(late)
        self.pickup.list_returns(SOURCE)
        before = self._bytes()
        called = []
        pickup = SourcePickup(
            "test-install-secret", journal=self.journal, providers=self.providers,
            on_manual_resolution=lambda source: called.append(source),
        )
        stale = pickup.resolve_notice(SOURCE, notice["notice_id"], first["resolution_token"])
        self.assertEqual(stale["reason"], "stale_resolution")
        self.assertEqual(called, [])
        self.assertEqual(self._bytes(), before)

    def test_forged_foreign_and_stale_tokens_leave_journal_unchanged(self) -> None:
        self._record(1)
        notice = self._notice(uncertain=True)
        listed = self.pickup.list_returns(SOURCE)
        before = self._bytes()
        for source, token in (
            (SOURCE, "0" * 64),
            (OTHER_SOURCE, listed["resolution_token"]),
            (SOURCE, "bad"),
        ):
            with self.subTest(source=source, token=token[:8]):
                try:
                    result = self.pickup.resolve_notice(source, notice["notice_id"], token)
                except ValueError:
                    result = None
                self.assertTrue(result is None or not result["resolved"])
                self.assertEqual(self._bytes(), before)

    def test_manual_pickup_empty_and_existing_lease_do_not_queue_or_reset_flags(self) -> None:
        self.journal.update_source_wake(SOURCE, "status", create=True)
        before = self._bytes()
        self.assertIsNone(self.pickup.open_manual_pickup(SOURCE))
        self.assertEqual(self._bytes(), before)
        self._record(1)
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        pre = self.journal.source_wake_snapshot(SOURCE)
        summary = self.pickup.open_manual_pickup(SOURCE)
        self.assertEqual(summary["notice_id"], plan["notice_id"])
        self.assertFalse(summary["created"])
        self.assertEqual(summary["returns"][0]["job_id"], plan["receipts"][0]["job_id"])
        self.assertEqual(self.journal.source_wake_snapshot(SOURCE), pre)

    def test_manual_pickup_and_signed_resolution_snapshot_preserve_delivery_latch(self) -> None:
        self._record(1)
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.journal.update_source_wake(
            SOURCE, "record_submission", plan["notice_id"],
            outcome="queued", queue_message_id="00000000-0000-0000-0000-000000000031",
        )

        opened = self.pickup.open_manual_pickup(SOURCE)
        self.assertTrue(opened["consumed"])
        self.assertFalse(opened["delivery_observed"])
        listed = self.pickup.list_returns(SOURCE)
        self.assertFalse(listed["notice"]["delivery_observed"])
        self.assertFalse(listed["resolution_snapshot"]["delivery_observed"])
        blocked = self.pickup.resolve_notice(
            SOURCE, plan["notice_id"], listed["resolution_token"]
        )
        self.assertFalse(blocked["resolved"])
        self.assertEqual(blocked["reason"], "awaiting_notice_delivery")
        self.assertFalse(self.journal.source_wake_snapshot(SOURCE)["notices"][0]["closed"])

        self.pickup.consume_notice(SOURCE, plan["notice_id"])
        stale = self.pickup.resolve_notice(
            SOURCE, plan["notice_id"], listed["resolution_token"]
        )
        self.assertEqual(stale["reason"], "stale_resolution")
        delivered = self.pickup.list_returns(SOURCE)
        self.assertTrue(delivered["resolution_snapshot"]["delivery_observed"])
        resolved = self.pickup.resolve_notice(
            SOURCE, plan["notice_id"], delivered["resolution_token"]
        )
        self.assertTrue(resolved["resolved"])

    def test_integrity_gap_rejects_before_observation_or_resolution(self) -> None:
        record = self._record(1)
        notice = self._notice(uncertain=True)
        before = self._bytes()
        with self.journal._lock:
            source = self.journal._get_journal(record.source_key)
            source.records.clear()
        with self.assertRaisesRegex(RuntimeError, "source_pickup_integrity_error"):
            self.pickup.list_returns(SOURCE)
        with self.assertRaisesRegex(RuntimeError, "source_pickup_integrity_error"):
            self.pickup.resolve_notice(SOURCE, notice["notice_id"], "0" * 64)
        self.assertEqual(self._bytes(), before)

    def test_atomic_resolution_failure_keeps_notice_open_and_callback_unrun(self) -> None:
        self._record(1)
        notice = self._notice(uncertain=True)
        listed = self.pickup.list_returns(SOURCE)
        before = self._bytes()
        called = []
        pickup = SourcePickup(
            "test-install-secret", journal=self.journal, providers=self.providers,
            on_manual_resolution=lambda source: called.append(source),
        )
        with mock.patch.object(journal_module, "_atomic_json_write", side_effect=OSError("fixture")):
            with self.assertRaisesRegex(OSError, "fixture"):
                pickup.resolve_notice(SOURCE, notice["notice_id"], listed["resolution_token"])
        self.assertEqual(self._bytes(), before)
        self.assertFalse(self.journal.source_wake_snapshot(SOURCE)["notices"][0]["closed"])
        self.assertEqual(called, [])

    def test_cas_pins_canonical_lifecycle_and_queue_evidence(self) -> None:
        record = self._record(1)
        plan = self.journal.update_source_wake(SOURCE, "prepare_notice")
        self.journal.update_source_wake(
            SOURCE, "record_submission", plan["notice_id"],
            outcome="queued", queue_message_id="00000000-0000-0000-0000-000000000021",
        )
        self.pickup.consume_notice(SOURCE, plan["notice_id"])
        token = self.pickup.list_returns(SOURCE)["resolution_token"]
        with self.journal._lock:
            source = self.journal._get_journal(record.source_key)
            source.source_wake._notices[0]["queue_message_id"] = "00000000-0000-0000-0000-000000000022"
            source._persist()
        before = self._bytes()
        stale = self.pickup.resolve_notice(SOURCE, plan["notice_id"], token)
        self.assertEqual(stale["reason"], "stale_resolution")
        self.assertEqual(self._bytes(), before)

        token = self.pickup.list_returns(SOURCE)["resolution_token"]
        with self.journal._lock:
            source = self.journal._get_journal(record.source_key)
            source.records[0].lifecycle = journal_module.UNCERTAIN
            source._persist()
        before = self._bytes()
        stale_lifecycle = self.pickup.resolve_notice(SOURCE, plan["notice_id"], token)
        self.assertEqual(stale_lifecycle["reason"], "stale_resolution")
        self.assertEqual(self._bytes(), before)

    def test_acknowledgement_requires_fresh_resolution_snapshot(self) -> None:
        record = self._record(1)
        notice = self._notice(uncertain=True)
        original = self.pickup.list_returns(SOURCE)
        self.journal.update_source_wake(
            SOURCE,
            "acknowledge_receipt",
            {
                "provider": record.provider,
                "completion_id": record.completion_id,
                "binding_generation": record.binding_generation,
                "job_id": record.job_id,
            },
            verified=True,
        )
        before = self._bytes()
        stale = self.pickup.resolve_notice(
            SOURCE, notice["notice_id"], original["resolution_token"]
        )
        self.assertEqual(stale["reason"], "stale_resolution")
        self.assertEqual(self._bytes(), before)
        refreshed = self.pickup.list_returns(SOURCE)
        self.assertEqual(refreshed["returns"], [])
        resolved = self.pickup.resolve_notice(
            SOURCE, notice["notice_id"], refreshed["resolution_token"]
        )
        self.assertTrue(resolved["resolved"])

    def test_changed_claim_and_generation_before_cas_reject_prior_token(self) -> None:
        record = self._record(1)
        notice = self._notice(uncertain=True)
        original = self.pickup.list_returns(SOURCE)
        with self.journal._lock:
            source = self.journal._get_journal(record.source_key)
            source.records[0].claimed = False
            source._persist()
        before = self._bytes()
        stale_claim = self.pickup.resolve_notice(
            SOURCE, notice["notice_id"], original["resolution_token"]
        )
        self.assertEqual(stale_claim["reason"], "stale_resolution")
        self.assertEqual(self._bytes(), before)
        self.assertFalse(self.journal.source_wake_snapshot(SOURCE)["notices"][0]["closed"])

        refreshed = self.pickup.list_returns(SOURCE)
        new_generation = "f" * 32
        with self.journal._lock:
            source = self.journal._get_journal(record.source_key)
            row = source.source_wake._receipts[0]
            source.records[0].binding_generation = new_generation
            source.records[0].job_id = journal_module._make_job_id(
                record.provider, record.completion_id, new_generation
            )
            row["binding_generation"] = new_generation
            row["job_id"] = source.records[0].job_id
            notice_record = source.source_wake._notices[0]
            notice_record["receipts"] = [
                "|".join((row["provider"], row["completion_id"], new_generation, row["job_id"]))
            ]
            source._persist()
        before = self._bytes()
        stale_generation = self.pickup.resolve_notice(
            SOURCE, notice["notice_id"], refreshed["resolution_token"]
        )
        self.assertEqual(stale_generation["reason"], "stale_resolution")
        self.assertEqual(self._bytes(), before)
        self.assertFalse(self.journal.source_wake_snapshot(SOURCE)["notices"][0]["closed"])

    def test_concurrent_lifecycle_writer_linearizes_after_close_and_callback_releases_global(self) -> None:
        scenarios = (
            (SOURCE, "lifecycle"),
            (OTHER_SOURCE, "claim"),
            ("7f3d1e4a-6b2c-4a9e-8d5f-1c2b3a4d5e6f", "generation"),
        )
        original_update = self.journal.update_source_wake
        original_sign = self.pickup._sign
        for index, (source_id, field) in enumerate(scenarios, start=1):
            with self.subTest(field=field):
                record = self._record(index, source=source_id)
                notice = self._notice(uncertain=True, source=source_id)
                token = self.pickup.list_returns(source_id)["resolution_token"]
                sign_entered = threading.Event()
                release_sign = threading.Event()
                writer_attempted = threading.Event()
                writer_acquired = threading.Event()
                writer_done = threading.Event()
                close_persisted = threading.Event()
                callback_reader_done = threading.Event()
                callback_capture = {}
                resolver_result = {}

                def gated_sign(snapshot):
                    signed = original_sign(snapshot)
                    sign_entered.set()
                    if not release_sign.wait(5):
                        raise TimeoutError("test release timed out")
                    return signed

                def observed_update(source, operation, *args, **kwargs):
                    result = original_update(source, operation, *args, **kwargs)
                    if source == source_id and operation == "resolve_notice_manual":
                        close_persisted.set()
                    return result

                def callback(source):
                    def read_in_other_thread():
                        key = journal_module._source_key(source)
                        with self.journal._lock:
                            callback_capture["wake"] = self.journal._get_journal(key).source_wake.to_dict()
                        callback_reader_done.set()

                    reader = threading.Thread(target=read_in_other_thread)
                    reader.start()
                    reader.join(2)
                    return {"fresh_delta_count": 0}

                pickup = SourcePickup(
                    "test-install-secret", journal=self.journal,
                    providers=self.providers, on_manual_resolution=callback,
                )

                def resolve():
                    resolver_result.update(
                        pickup.resolve_notice(source_id, notice["notice_id"], token)
                    )

                def change_canonical():
                    writer_attempted.set()
                    with self.journal._lock:
                        writer_acquired.set()
                        source = self.journal._get_journal(record.source_key)
                        canonical = source.records[0]
                        if field == "lifecycle":
                            canonical.lifecycle = journal_module.UNCERTAIN
                        elif field == "claim":
                            canonical.claimed = False
                        else:
                            row = source.source_wake._receipts[0]
                            generation = "f" * 32
                            canonical.binding_generation = generation
                            canonical.job_id = journal_module._make_job_id(
                                canonical.provider, canonical.completion_id, generation
                            )
                            row["binding_generation"] = generation
                            row["job_id"] = canonical.job_id
                            source.source_wake._notices[0]["receipts"] = [
                                "|".join((row["provider"], row["completion_id"], generation, row["job_id"]))
                            ]
                        source._persist()
                    writer_done.set()

                with mock.patch.object(pickup, "_sign", side_effect=gated_sign), \
                        mock.patch.object(self.journal, "update_source_wake", side_effect=observed_update):
                    resolver = threading.Thread(target=resolve)
                    resolver.start()
                    self.assertTrue(sign_entered.wait(2), "resolver did not reach the signed snapshot")
                    writer = threading.Thread(target=change_canonical)
                    writer.start()
                    self.assertTrue(writer_attempted.wait(2), "canonical writer did not attempt lock")
                    self.assertFalse(writer_acquired.wait(0.1), "writer crossed the CAS lock boundary")
                    release_sign.set()
                    resolver.join(3)
                    self.assertFalse(resolver.is_alive(), "resolver did not finish")
                    self.assertTrue(close_persisted.is_set(), "notice close was not persisted")
                    writer.join(3)
                    self.assertFalse(writer.is_alive(), "canonical writer did not resume")

                self.assertTrue(writer_acquired.is_set())
                self.assertTrue(writer_done.is_set())
                self.assertTrue(resolver_result["resolved"])
                self.assertTrue(callback_reader_done.is_set(), "callback could not acquire journal lock cross-thread")
                self.assertTrue(callback_capture["wake"]["notices"][0]["closed"])

    def test_retained_member_absent_from_both_sides_is_metadata_only(self) -> None:
        record = self._record(1)
        notice = self._notice(uncertain=True)
        self.pickup.list_returns(SOURCE)
        self.journal.update_source_wake(
            SOURCE, "acknowledge_receipt",
            {
                "provider": record.provider,
                "completion_id": record.completion_id,
                "binding_generation": record.binding_generation,
                "job_id": record.job_id,
            },
            verified=True,
        )
        with self.journal._lock:
            source = self.journal._get_journal(record.source_key)
            source._remove_record(record)
        listed = self.pickup.list_returns(SOURCE)
        self.assertEqual(listed["returns"], [])
        self.assertEqual(
            listed["resolution_snapshot"]["observed_receipts"][0]["state"],
            "retention_absent",
        )
        resolved = self.pickup.resolve_notice(
            SOURCE, notice["notice_id"], listed["resolution_token"]
        )
        self.assertTrue(resolved["resolved"])
        self.assertEqual(resolved["remaining_manual_count"], 0)

    def test_callback_failure_preserves_closure_and_returns_fixed_evidence(self) -> None:
        self._record(1)
        notice = self._notice(uncertain=True)
        listed = self.pickup.list_returns(SOURCE)

        def fail(_source):
            raise RuntimeError("secret exception detail")

        pickup = SourcePickup(
            "test-install-secret", journal=self.journal, providers=self.providers,
            on_manual_resolution=fail,
        )
        result = pickup.resolve_notice(SOURCE, notice["notice_id"], listed["resolution_token"])
        self.assertTrue(result["resolved"])
        self.assertTrue(result["callback_error"])
        self.assertNotIn("secret exception detail", json.dumps(result))
        self.assertTrue(self.journal.source_wake_snapshot(SOURCE)["notices"][0]["closed"])


if __name__ == "__main__":
    unittest.main()
