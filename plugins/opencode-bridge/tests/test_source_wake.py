from __future__ import annotations

import ast
import importlib.util
import json
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.request
from pathlib import Path
from unittest import mock


SCRIPT = Path(__file__).parents[1] / "scripts" / "source_wake.py"
sys.path.insert(0, str(SCRIPT.parent))
SPEC = importlib.util.spec_from_file_location("source_wake", SCRIPT)
assert SPEC and SPEC.loader
wake = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = wake
SPEC.loader.exec_module(wake)

from return_journal import ReturnRecord

SOURCE = "01a00000-0000-7000-8000-1f159f67708b"
OTHER_SOURCE = "6f1c3e4a-2b7d-4c9e-8a5f-0d1e2f3a4b5c"
GEN = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
COUNTERS = {"socket": 0, "spawn": 0, "urlopen": 0, "sleep": 0, "thread": 0}
PATCHERS: list[mock._patch] = []


def _blocked(name: str):
    def _call(*args, **kwargs):
        COUNTERS[name] += 1
        raise AssertionError(f"source_wake runtime guard blocked a {name} call")

    return _call


def setUpModule() -> None:
    PATCHERS.extend(
        [
            mock.patch.object(socket, "socket", side_effect=_blocked("socket")),
            mock.patch.object(subprocess, "Popen", side_effect=_blocked("spawn")),
            mock.patch.object(subprocess, "run", side_effect=_blocked("spawn")),
            mock.patch.object(urllib.request, "urlopen", side_effect=_blocked("urlopen")),
            mock.patch.object(time, "sleep", side_effect=_blocked("sleep")),
            mock.patch.object(threading, "Thread", side_effect=_blocked("thread")),
        ]
    )
    for patcher in PATCHERS:
        patcher.start()


def tearDownModule() -> None:
    while PATCHERS:
        PATCHERS.pop().stop()
    if any(COUNTERS.values()):
        raise AssertionError(f"runtime calls observed: {COUNTERS}")


def make_receipt(
    index: int,
    *,
    provider: str | None = None,
    generation: str = GEN,
    job_id: str | None = None,
    workspace: str | None = None,
    session: str | None = None,
) -> dict:
    return {
        "provider": provider or ("codex" if index % 3 == 0 else "opencode"),
        "completion_id": "completion:" + format(index, "064x"),
        "binding_generation": generation,
        "job_id": job_id or f"job-{index:05d}",
        "workspace": workspace or rf"C:\Demo\PetCrew\{index % 4}",
        "session": session or f"ses_{index:05d}",
    }


def queue_uuid(seed: int) -> str:
    import uuid

    return str(uuid.UUID(int=seed))


class SourceWakeTests(unittest.TestCase):
    @staticmethod
    def _intake_many(state, count: int) -> None:
        for index in range(count):
            result = state.intake_receipt(SOURCE, make_receipt(index))
            if not result["accepted"]:
                raise AssertionError(result)

    def test_forty_eight_results_are_retained_while_one_notice_is_pending(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        first_receipt = state.intake_receipt(SOURCE, make_receipt(0))
        self.assertTrue(first_receipt["accepted"])
        plans = [state.prepare_notice(SOURCE)]
        self.assertIsNotNone(plans[0])
        for index in range(1, 48):
            result = state.intake_receipt(SOURCE, make_receipt(index))
            self.assertTrue(result["accepted"])
            self.assertFalse(result["duplicate"])
        plans.append(state.prepare_notice(SOURCE))
        self.assertEqual([plan for plan in plans if plan is not None], [plans[0]])
        status = state.status(SOURCE)
        self.assertEqual(status["pending_count"], 48)
        self.assertEqual(status["acknowledged_count"], 0)
        self.assertEqual(plans[0]["count"], 1)
        listing = state.list_pending(SOURCE)
        self.assertEqual(listing["count"], 48)
        self.assertEqual(listing["notice_id"], plans[0]["notice_id"])
        providers = {receipt["provider"] for receipt in listing["receipts"]}
        self.assertEqual(providers, {"opencode", "codex"})
        workspaces = {receipt["workspace"] for receipt in listing["receipts"]}
        self.assertEqual(len(workspaces), 4)
        job_ids = [receipt["job_id"] for receipt in listing["receipts"]]
        self.assertEqual(len(set(job_ids)), 48)

    def test_duplicate_intake_changes_no_notice_or_acknowledgement(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        receipt = make_receipt(0)
        state.intake_receipt(SOURCE, receipt)
        plan = state.prepare_notice(SOURCE)
        self.assertEqual(plan["count"], 1)
        before = state.to_json()
        duplicate = state.intake_receipt(SOURCE, receipt)
        self.assertTrue(duplicate["duplicate"])
        self.assertFalse(duplicate["accepted"])
        self.assertEqual(state.to_json(), before)
        self.assertIsNone(state.prepare_notice(SOURCE))
        with self.assertRaises(wake.SourceWakeValueError):
            state.intake_receipt(
                SOURCE,
                dict(receipt, binding_generation="ffffffffffffffffffffffffffffffff"),
            )
        self.assertEqual(state.to_json(), before)
        with self.assertRaises(wake.SourceWakeValueError):
            state.intake_receipt(OTHER_SOURCE, make_receipt(1))
        self.assertEqual(state.to_json(), before)
        with self.assertRaises(wake.SourceWakeValueError):
            state.intake_receipt(SOURCE, {**make_receipt(1), "prompt": "secret"})
        self.assertEqual(state.to_json(), before)

    def test_two_sources_keep_independent_notices(self) -> None:
        left = wake.SourceWakeState.create(SOURCE)
        right = wake.SourceWakeState.create(OTHER_SOURCE)
        left.intake_receipt(SOURCE, make_receipt(0))
        right.intake_receipt(OTHER_SOURCE, make_receipt(1))
        left_plan = left.prepare_notice(SOURCE)
        with self.assertRaises(wake.SourceWakeValueError):
            right.prepare_notice(SOURCE)
        right_plan = right.prepare_notice(OTHER_SOURCE)
        self.assertIsNotNone(left_plan)
        self.assertIsNotNone(right_plan)
        self.assertNotEqual(left_plan["notice_id"], right_plan["notice_id"])
        right.consume_notice(OTHER_SOURCE, right_plan["notice_id"])
        left_status = left.status(SOURCE)
        self.assertEqual(left_status["pending_count"], 1)
        self.assertFalse(left_status["notice"]["consumed"])
        with self.assertRaises(wake.SourceWakeValueError):
            left.consume_notice(OTHER_SOURCE, left_plan["notice_id"])
        self.assertFalse(left.status(SOURCE)["notice"]["consumed"])

    def test_consume_read_ack_terminal_then_fresh_receipt_opens_one_new_notice(
        self,
    ) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        self._intake_many(state, 48)
        first = state.prepare_notice(SOURCE)
        self.assertEqual(first["count"], 48)
        state.consume_notice(SOURCE, first["notice_id"])
        listing = state.list_pending(SOURCE)
        self.assertEqual(listing["count"], 48)
        for index in range(48):
            result = state.acknowledge_receipt(
                SOURCE, make_receipt(index), verified=True
            )
            self.assertEqual(result["status"], "acknowledged")
        terminal = state.source_terminal(SOURCE, "terminal-0001")
        self.assertTrue(terminal["accepted"])
        self.assertTrue(terminal["closed"])
        self.assertIsNone(terminal["plan"])
        self.assertEqual(terminal["delta_count"], 0)
        status = state.status(SOURCE)
        self.assertEqual(status["pending_count"], 0)
        self.assertEqual(status["acknowledged_count"], 48)
        self.assertIsNone(status["notice"])
        self.assertEqual(status["closed_notice_count"], 1)
        self.assertIsNone(state.prepare_notice(SOURCE))
        fresh = state.intake_receipt(SOURCE, make_receipt(48))
        self.assertTrue(fresh["accepted"])
        second = state.prepare_notice(SOURCE)
        self.assertEqual(second["count"], 1)
        self.assertEqual(second["receipts"][0]["job_id"], make_receipt(48)["job_id"])
        self.assertEqual(state.status(SOURCE)["pending_count"], 1)

    def test_arrival_after_list_snapshot_gets_exactly_one_new_plan(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        self._intake_many(state, 48)
        first = state.prepare_notice(SOURCE)
        state.consume_notice(SOURCE, first["notice_id"])
        snapshot = state.list_pending(SOURCE)
        self.assertEqual(snapshot["count"], 48)
        self.assertTrue(state.intake_receipt(SOURCE, make_receipt(48))["accepted"])
        self.assertIsNone(state.prepare_notice(SOURCE))
        terminal = state.source_terminal(SOURCE, "terminal-0001")
        self.assertTrue(terminal["closed"])
        plan = terminal["plan"]
        self.assertIsNotNone(plan)
        self.assertEqual(terminal["delta_count"], 1)
        self.assertEqual(plan["count"], 1)
        self.assertEqual(plan["receipts"][0]["job_id"], make_receipt(48)["job_id"])
        planned_ids = {receipt["job_id"] for receipt in plan["receipts"]}
        self.assertFalse(
            planned_ids & {make_receipt(index)["job_id"] for index in range(48)}
        )
        status = state.status(SOURCE)
        self.assertEqual(status["pending_count"], 49)
        self.assertEqual(status["acknowledged_count"], 0)
        self.assertEqual(status["closed_notice_count"], 1)
        self.assertIsNone(state.prepare_notice(SOURCE))

    def test_repeated_terminal_event_has_zero_new_effect(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        state.intake_receipt(SOURCE, make_receipt(0))
        first = state.prepare_notice(SOURCE)
        state.consume_notice(SOURCE, first["notice_id"])
        closed = state.source_terminal(SOURCE, "terminal-dup")
        self.assertTrue(closed["closed"])
        self.assertIsNone(closed["plan"])
        repeat = state.source_terminal(SOURCE, "terminal-dup")
        self.assertFalse(repeat["accepted"])
        self.assertEqual(repeat["reason"], "duplicate_terminal")
        self.assertIsNone(repeat["plan"])
        self.assertEqual(state.status(SOURCE)["closed_notice_count"], 1)
        foreign = state.source_terminal(OTHER_SOURCE, "terminal-later")
        self.assertFalse(foreign["accepted"])
        self.assertEqual(foreign["reason"], "foreign_source")
        self.assertEqual(state.status(SOURCE)["closed_notice_count"], 1)
        self.assertTrue(state.intake_receipt(SOURCE, make_receipt(1))["accepted"])
        second = state.prepare_notice(SOURCE)
        self.assertIsNotNone(second)
        held = state.source_terminal(SOURCE, "terminal-later")
        self.assertTrue(held["accepted"])
        self.assertEqual(held["reason"], "notice not consumed")
        self.assertFalse(held["closed"])
        self.assertIsNone(held["plan"])
        self.assertEqual(state.status(SOURCE)["closed_notice_count"], 1)

    def test_observed_read_failure_stays_manual_with_zero_wake_loop(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        self._intake_many(state, 48)
        first = state.prepare_notice(SOURCE)
        state.consume_notice(SOURCE, first["notice_id"])
        state.list_pending(SOURCE)
        before = state.to_json()
        for index in range(48):
            result = state.acknowledge_receipt(
                SOURCE, make_receipt(index), verified=False
            )
            self.assertEqual(result["status"], "unverified")
            self.assertFalse(result["acknowledged"])
        self.assertEqual(state.to_json(), before)
        terminal = state.source_terminal(SOURCE, "terminal-0001")
        self.assertTrue(terminal["closed"])
        self.assertIsNone(terminal["plan"])
        self.assertEqual(terminal["delta_count"], 0)
        status = state.status(SOURCE)
        self.assertEqual(status["pending_count"], 48)
        self.assertEqual(status["acknowledged_count"], 0)
        self.assertEqual(status["closed_notice_count"], 1)
        self.assertIsNone(state.prepare_notice(SOURCE))
        self.assertEqual(state.status(SOURCE)["closed_notice_count"], 1)

    def test_source_terminal_before_consume_retains_the_outstanding_notice(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        state.intake_receipt(SOURCE, make_receipt(0))
        first = state.prepare_notice(SOURCE)
        terminal = state.source_terminal(SOURCE, "terminal-early")
        self.assertTrue(terminal["accepted"])
        self.assertFalse(terminal["closed"])
        self.assertIsNone(terminal["plan"])
        self.assertEqual(terminal["reason"], "notice not consumed")
        status = state.status(SOURCE)
        self.assertIsNotNone(status["notice"])
        self.assertEqual(status["closed_notice_count"], 0)
        self.assertIsNone(state.prepare_notice(SOURCE))
        state.consume_notice(SOURCE, first["notice_id"])
        closed = state.source_terminal(SOURCE, "terminal-after-consume")
        self.assertTrue(closed["closed"])
        self.assertEqual(state.status(SOURCE)["closed_notice_count"], 1)

    def test_restart_after_persisted_intent_is_uncertain_with_zero_retry(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        state.intake_receipt(SOURCE, make_receipt(0))
        plan = state.prepare_notice(SOURCE)
        raw = state.to_json()
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "source-wake.json"
            path.write_text(raw, encoding="utf-8")
            reloaded = wake.SourceWakeState.from_json(
                path.read_text(encoding="utf-8")
            )
        status = reloaded.status(SOURCE)
        self.assertEqual(status["notice"]["queue_state"], "uncertain")
        self.assertEqual(status["notice"]["notice_id"], plan["notice_id"])
        self.assertEqual(status["pending_count"], 1)
        self.assertIsNone(reloaded.prepare_notice(SOURCE))
        self.assertEqual(reloaded.status(SOURCE)["closed_notice_count"], 0)
        self.assertTrue(reloaded.to_dict()["receipts"][0]["noticed"])
        terminal = reloaded.source_terminal(SOURCE, "terminal-0001")
        self.assertFalse(terminal["closed"])
        self.assertIsNone(terminal["plan"])
        self.assertEqual(terminal["reason"], "uncertain notice retained")

    def test_restart_of_a_queued_notice_keeps_one_outstanding(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        state.intake_receipt(SOURCE, make_receipt(0))
        plan = state.prepare_notice(SOURCE)
        recorded = state.record_submission(
            SOURCE,
            plan["notice_id"],
            outcome="queued",
            queue_message_id=queue_uuid(7),
        )
        self.assertEqual(recorded["queue_state"], "queued")
        state.consume_notice(SOURCE, plan["notice_id"])
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "source-wake.json"
            path.write_text(state.to_json(), encoding="utf-8")
            reloaded = wake.SourceWakeState.from_json(
                path.read_text(encoding="utf-8")
            )
        status = reloaded.status(SOURCE)
        self.assertEqual(status["notice"]["queue_state"], "queued")
        self.assertEqual(status["notice"]["notice_id"], plan["notice_id"])
        self.assertTrue(status["notice"]["consumed"])
        self.assertIsNone(reloaded.prepare_notice(SOURCE))
        self.assertEqual(reloaded.status(SOURCE)["closed_notice_count"], 0)
        with self.assertRaises(wake.SourceWakeValueError):
            reloaded.record_submission(
                SOURCE, plan["notice_id"], outcome="queued", queue_message_id=queue_uuid(8)
            )

    def test_malformed_or_foreign_queue_evidence_marks_uncertain(self) -> None:
        cases = [
            {"outcome": "queued", "queue_message_id": "not-a-uuid"},
            {"outcome": "queued", "queue_message_id": None},
            {"outcome": "timeout"},
            {"outcome": "surprised"},
        ]
        for case in cases:
            with self.subTest(case=case):
                state = wake.SourceWakeState.create(SOURCE)
                state.intake_receipt(SOURCE, make_receipt(0))
                plan = state.prepare_notice(SOURCE)
                recorded = state.record_submission(
                    SOURCE, plan["notice_id"], **case
                )
                self.assertEqual(recorded["queue_state"], "uncertain")
                self.assertIsNone(recorded["queue_message_id"])
                self.assertIsNone(state.prepare_notice(SOURCE))
                reloaded = wake.SourceWakeState.from_json(state.to_json())
                self.assertEqual(
                    reloaded.status(SOURCE)["notice"]["queue_state"], "uncertain"
                )
                terminal = reloaded.source_terminal(SOURCE, "terminal-0001")
                self.assertFalse(terminal["closed"])
                self.assertIsNone(terminal["plan"])

        state = wake.SourceWakeState.create(SOURCE)
        state.intake_receipt(SOURCE, make_receipt(0))
        first = state.prepare_notice(SOURCE)
        shared = queue_uuid(11)
        state.record_submission(
            SOURCE, first["notice_id"], outcome="queued", queue_message_id=shared
        )
        state.consume_notice(SOURCE, first["notice_id"])
        state.source_terminal(SOURCE, "terminal-0001")
        self.assertTrue(state.intake_receipt(SOURCE, make_receipt(1))["accepted"])
        second = state.prepare_notice(SOURCE)
        foreign = state.record_submission(
            SOURCE,
            second["notice_id"],
            outcome="queued",
            queue_message_id=shared,
        )
        self.assertEqual(foreign["queue_state"], "uncertain")
        self.assertEqual(foreign["reason"], "foreign queue evidence")

    def test_proven_no_spawn_failure_is_retained_for_manual_pickup(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        self._intake_many(state, 2)
        plan = state.prepare_notice(SOURCE)
        recorded = state.record_submission(SOURCE, plan["notice_id"], outcome="no_spawn")
        self.assertEqual(recorded["queue_state"], "retained_manual")
        self.assertIsNone(state.prepare_notice(SOURCE))
        reloaded = wake.SourceWakeState.from_json(state.to_json())
        self.assertEqual(
            reloaded.status(SOURCE)["notice"]["queue_state"], "retained_manual"
        )
        reloaded.consume_notice(SOURCE, plan["notice_id"])
        terminal = reloaded.source_terminal(SOURCE, "terminal-0001")
        self.assertTrue(terminal["closed"])
        self.assertIsNone(terminal["plan"])
        closed = reloaded.to_dict()["notices"][0]
        self.assertEqual(closed["queue_state"], "retained_manual")
        self.assertTrue(closed["closed"])
        self.assertTrue(reloaded.intake_receipt(SOURCE, make_receipt(2))["accepted"])
        fresh = reloaded.prepare_notice(SOURCE)
        self.assertEqual(fresh["count"], 1)
        self.assertEqual(fresh["receipts"][0]["job_id"], make_receipt(2)["job_id"])

    def test_opted_in_source_terminal_reprepares_proven_no_spawn_once(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        self._intake_many(state, 2)
        plan = state.prepare_notice(SOURCE)
        state.record_submission(SOURCE, plan["notice_id"], outcome="no_spawn",
                                retryable_no_spawn=True)
        terminal = state.source_terminal(SOURCE, "retry-terminal", allow_no_spawn_retry=True)
        self.assertEqual(terminal["plan"]["notice_id"], plan["notice_id"])
        self.assertEqual(terminal["plan"]["count"], 2)
        self.assertTrue(state.to_dict()["notices"][0]["retry_attempted"])
        recorded = state.record_submission(SOURCE, plan["notice_id"], outcome="no_spawn",
                                           retryable_no_spawn=True)
        self.assertEqual(recorded["queue_state"], "retained_manual")
        again = wake.SourceWakeState.from_json(state.to_json()).source_terminal(
            SOURCE, "retry-terminal-2", allow_no_spawn_retry=True)
        self.assertIsNone(again["plan"])

    def test_foreign_unread_and_unverified_ack_leave_state_unchanged(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        state.intake_receipt(SOURCE, make_receipt(0))
        plan = state.prepare_notice(SOURCE)
        state.consume_notice(SOURCE, plan["notice_id"])
        before = state.to_json()
        unverified = state.acknowledge_receipt(
            SOURCE, make_receipt(0), verified=False
        )
        self.assertEqual(unverified["status"], "unverified")
        self.assertEqual(state.to_json(), before)
        unread = state.acknowledge_receipt(SOURCE, make_receipt(0), verified=True)
        self.assertEqual(unread["status"], "unread")
        self.assertEqual(state.to_json(), before)
        foreign_receipt = state.acknowledge_receipt(
            SOURCE, make_receipt(999), verified=True
        )
        self.assertEqual(foreign_receipt["status"], "foreign_receipt")
        self.assertEqual(state.to_json(), before)
        foreign_source = state.acknowledge_receipt(
            OTHER_SOURCE, make_receipt(0), verified=True
        )
        self.assertEqual(foreign_source["status"], "foreign_source")
        self.assertEqual(state.to_json(), before)
        state.list_pending(SOURCE)
        accepted = state.acknowledge_receipt(SOURCE, make_receipt(0), verified=True)
        self.assertEqual(accepted["status"], "acknowledged")
        self.assertEqual(state.status(SOURCE)["acknowledged_count"], 1)

    def test_duplicate_acknowledgement_is_idempotent(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        state.intake_receipt(SOURCE, make_receipt(0))
        plan = state.prepare_notice(SOURCE)
        state.consume_notice(SOURCE, plan["notice_id"])
        state.list_pending(SOURCE)
        first = state.acknowledge_receipt(SOURCE, make_receipt(0), verified=True)
        self.assertEqual(first["status"], "acknowledged")
        after_first = state.to_json()
        second = state.acknowledge_receipt(SOURCE, make_receipt(0), verified=True)
        self.assertEqual(second["status"], "duplicate")
        self.assertTrue(second["acknowledged"])
        self.assertEqual(state.to_json(), after_first)
        third = state.acknowledge_receipt(SOURCE, make_receipt(0), verified=False)
        self.assertEqual(third["status"], "duplicate")
        self.assertEqual(state.to_json(), after_first)
        self.assertEqual(state.status(SOURCE)["acknowledged_count"], 1)

    def test_capacity_overflow_preserves_every_existing_identity(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        self._intake_many(state, wake.MAX_PENDING_IDENTITIES)
        overflow = state.intake_receipt(SOURCE, make_receipt(wake.MAX_PENDING_IDENTITIES))
        self.assertFalse(overflow["accepted"])
        self.assertTrue(overflow["overflow"])
        self.assertEqual(overflow["pending_count"], wake.MAX_PENDING_IDENTITIES)
        self.assertTrue(state.status(SOURCE)["overflow"])
        duplicate = state.intake_receipt(SOURCE, make_receipt(0))
        self.assertTrue(duplicate["duplicate"])
        self.assertFalse(duplicate["overflow"])
        listing = state.list_pending(SOURCE)
        self.assertEqual(listing["count"], wake.MAX_PENDING_IDENTITIES)
        listed = {receipt["job_id"] for receipt in listing["receipts"]}
        expected = {make_receipt(index)["job_id"] for index in range(wake.MAX_PENDING_IDENTITIES)}
        self.assertEqual(listed, expected)
        self.assertNotIn(
            make_receipt(wake.MAX_PENDING_IDENTITIES)["job_id"], listed
        )
        reloaded = wake.SourceWakeState.from_json(state.to_json())
        self.assertEqual(
            reloaded.status(SOURCE)["pending_count"], wake.MAX_PENDING_IDENTITIES
        )
        with self.assertRaises(wake.SourceWakeValueError):
            payload = state.to_dict()
            for index in range(wake.MAX_PENDING_IDENTITIES, wake.MAX_PENDING_IDENTITIES + 4):
                row = dict(payload["receipts"][0])
                row.update(
                    {
                        "completion_id": "completion:" + format(index, "064x"),
                        "job_id": f"job-{index:05d}",
                        "seq": index,
                    }
                )
                payload["receipts"].append(row)
            wake.SourceWakeState.from_dict(payload)

    def test_serialization_has_no_prompts_transcripts_tools_or_credentials(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        hostile = {
            **make_receipt(0),
            "prompt": "TOP-SECRET-PROMPT",
            "transcript": "assistant transcript",
            "tool": "tool body",
            "credential": "bearer-token",
        }
        with self.assertRaises(wake.SourceWakeValueError):
            state.intake_receipt(SOURCE, hostile)
        self.assertEqual(state.status(SOURCE)["pending_count"], 0)
        self._intake_many(state, 3)
        plan = state.prepare_notice(SOURCE)
        state.consume_notice(SOURCE, plan["notice_id"])
        state.list_pending(SOURCE)
        state.acknowledge_receipt(SOURCE, make_receipt(0), verified=True)
        raw = state.to_json()
        lowered = raw.lower()
        for needle in (
            "prompt",
            "transcript",
            "credential",
            "secret",
            "bearer",
            "tool",
            "reasoning",
            "top-secret",
        ):
            self.assertNotIn(needle, lowered)
        payload = json.loads(raw)
        allowed = {
            "version",
            "source_id",
            "seq",
            "receipts",
            "notices",
            "terminal_tokens",
            "provider",
            "completion_id",
            "binding_generation",
            "job_id",
            "workspace",
            "session",
            "state",
            "notice_id",
            "observed_in",
            "noticed",
            "queue_state",
            "queue_message_id",
            "consumed",
            "closed",
            "delivery_observed",
            "retryable_no_spawn",
            "retry_attempted",
        }
        seen: set[str] = set()

        def walk(node) -> None:
            if isinstance(node, dict):
                for key, value in node.items():
                    seen.add(key)
                    walk(value)
            elif isinstance(node, list):
                for value in node:
                    walk(value)

        walk(payload)
        self.assertEqual(seen - allowed, set())

    def test_engine_declares_no_network_process_or_background_runtime(self) -> None:
        source = SCRIPT.read_text(encoding="utf-8")
        tree = ast.parse(source)
        imported: set[str] = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                imported.update(alias.name.split(".")[0] for alias in node.names)
            elif isinstance(node, ast.ImportFrom) and node.module:
                imported.add(node.module.split(".")[0])
        self.assertEqual(
            imported
            & {
                "socket",
                "subprocess",
                "threading",
                "urllib",
                "requests",
                "http",
                "asyncio",
                "multiprocessing",
                "webbrowser",
            },
            set(),
        )
        self.assertEqual(
            [node for node in ast.walk(tree) if isinstance(node, ast.Global)], []
        )
        self.assertEqual(
            [
                node
                for node in ast.walk(tree)
                if isinstance(node, ast.Call)
                and isinstance(node.func, ast.Name)
                and node.func.id in {"open", "eval", "exec", "input"}
            ],
            [],
        )
        before = dict(COUNTERS)
        state = wake.SourceWakeState.create(SOURCE)
        state.intake_receipt(SOURCE, make_receipt(0))
        plan = state.prepare_notice(SOURCE)
        state.record_submission(
            SOURCE, plan["notice_id"], outcome="queued", queue_message_id=queue_uuid(3)
        )
        state.consume_notice(SOURCE, plan["notice_id"])
        state.list_pending(SOURCE)
        state.acknowledge_receipt(SOURCE, make_receipt(0), verified=True)
        state.source_terminal(SOURCE, "terminal-0001")
        wake.SourceWakeState.from_json(state.to_json())
        self.assertEqual(COUNTERS, before)
        self.assertEqual(sum(COUNTERS.values()), 0)

    def test_startup_reconnect_listing_and_status_create_no_submission(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        self.assertIsNone(state.status(SOURCE)["notice"])
        listing = state.list_pending(SOURCE)
        self.assertEqual(listing["count"], 0)
        self.assertIsNone(listing["notice_id"])
        self.assertIsNone(state.status(SOURCE)["notice"])
        self.assertIsNone(state.prepare_notice(SOURCE))
        reloaded = wake.SourceWakeState.from_json(state.to_json())
        self.assertIsNone(reloaded.status(SOURCE)["notice"])
        self.assertEqual(reloaded.list_pending(SOURCE)["count"], 0)
        self.assertIsNone(reloaded.prepare_notice(SOURCE))
        self.assertEqual(reloaded.status(SOURCE)["closed_notice_count"], 0)


    def test_production_return_record_identity_roundtrip_and_multi_provider(
        self,
    ) -> None:
        records = [
            ReturnRecord(
                provider,
                SOURCE,
                "completion:" + format(index, "064x"),
                GEN,
            )
            for index, provider in ((5, "opencode"), (6, "codex"))
        ]
        self.assertEqual(
            [type(record.binding_generation) for record in records], [str, str]
        )
        state = wake.SourceWakeState.create(SOURCE)
        receipts = []
        for record in records:
            receipt = {
                "provider": record.provider,
                "completion_id": record.completion_id,
                "binding_generation": record.binding_generation,
                "job_id": record.job_id,
                "workspace": "C:/Demo/PetCrew",
                "session": "fixture-session",
            }
            receipts.append(receipt)
            result = state.intake_receipt(SOURCE, receipt)
            self.assertTrue(result["accepted"])
            self.assertEqual(
                result["receipt"],
                "|".join(
                    [record.provider, record.completion_id, GEN, record.job_id]
                ),
            )
        plan = state.prepare_notice(SOURCE)
        self.assertEqual(plan["count"], 2)
        listing = state.list_pending(SOURCE)
        self.assertEqual(
            {entry["provider"] for entry in listing["receipts"]},
            {"opencode", "codex"},
        )
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "source-wake.json"
            path.write_text(state.to_json(), encoding="utf-8")
            reloaded = wake.SourceWakeState.from_json(
                path.read_text(encoding="utf-8")
            )
        reloaded_rows = reloaded.to_dict()["receipts"]
        self.assertEqual(len(reloaded_rows), 2)
        for record, receipt in zip(records, receipts):
            row = next(
                item for item in reloaded_rows if item["job_id"] == record.job_id
            )
            self.assertEqual(row["provider"], receipt["provider"])
            self.assertEqual(row["completion_id"], receipt["completion_id"])
            self.assertEqual(row["binding_generation"], receipt["binding_generation"])
            self.assertEqual(row["binding_generation"], GEN)
            self.assertEqual(row["job_id"], receipt["job_id"])
            self.assertEqual(
                wake._identity_text(row),
                "|".join(
                    [record.provider, record.completion_id, GEN, record.job_id]
                ),
            )

    def test_binding_generation_format_rejects_non_string_and_malformed_tokens(
        self,
    ) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        before = state.to_json()
        rejected = [
            1,
            0,
            True,
            False,
            None,
            [],
            {},
            "",
            "a" * 201,
            "pipe|bearing",
            "control" + chr(7) + "value",
            "newline" + chr(10) + "value",
            "tab" + chr(9) + "value",
        ]
        for value in rejected:
            with self.subTest(value=value):
                with self.assertRaises(wake.SourceWakeValueError):
                    state.intake_receipt(
                        SOURCE, {**make_receipt(0), "binding_generation": value}
                    )
                self.assertEqual(state.to_json(), before)
        with self.assertRaises(wake.SourceWakeValueError):
            state.intake_receipt(SOURCE, {**make_receipt(0), "job_id": "job|split"})
        self.assertEqual(state.to_json(), before)
        legacy_payload = {
            "version": 1,
            "source_id": SOURCE,
            "seq": 1,
            "receipts": [
                {
                    **make_receipt(0),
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
        with self.assertRaises(wake.SourceWakeValueError):
            wake.SourceWakeState.from_dict(legacy_payload)
        accepted = state.intake_receipt(SOURCE, make_receipt(0))
        self.assertTrue(accepted["accepted"])
        self.assertEqual(state.to_dict()["receipts"][0]["binding_generation"], GEN)

    def test_string_generation_sort_is_deterministic_across_reload(self) -> None:
        generations = [
            "ffffffffffffffffffffffffffffffff",
            "00000000000000000000000000000001",
            GEN,
        ]
        state = wake.SourceWakeState.create(SOURCE)
        for index, generation in enumerate(generations):
            result = state.intake_receipt(
                SOURCE, make_receipt(index, generation=generation)
            )
            self.assertTrue(result["accepted"])
        first = state.list_pending(SOURCE)["receipts"]
        second = state.list_pending(SOURCE)["receipts"]
        self.assertEqual(first, second)
        self.assertEqual(
            first,
            sorted(
                first,
                key=lambda entry: (
                    entry["provider"],
                    entry["completion_id"],
                    entry["binding_generation"],
                    entry["job_id"],
                ),
            ),
        )
        self.assertEqual(
            sorted(entry["binding_generation"] for entry in first),
            sorted(generations),
        )
        reloaded = wake.SourceWakeState.from_json(state.to_json())
        self.assertEqual(reloaded.list_pending(SOURCE)["receipts"], first)
        plan = state.prepare_notice(SOURCE)
        self.assertEqual(plan["count"], 3)

    def test_late_observed_failed_read_stays_manual_never_auto_wakes(self) -> None:
        state = wake.SourceWakeState.create(SOURCE)
        self.assertTrue(state.intake_receipt(SOURCE, make_receipt(1))["accepted"])
        plan = state.prepare_notice(SOURCE)
        recorded = state.record_submission(
            SOURCE,
            plan["notice_id"],
            outcome="queued",
            queue_message_id=queue_uuid(21),
        )
        self.assertEqual(recorded["queue_state"], "queued")
        self.assertTrue(state.intake_receipt(SOURCE, make_receipt(2))["accepted"])
        state.consume_notice(SOURCE, plan["notice_id"])
        listing = state.list_pending(SOURCE)
        self.assertEqual(listing["count"], 2)
        self.assertEqual(
            state.acknowledge_receipt(SOURCE, make_receipt(1), verified=True)[
                "status"
            ],
            "acknowledged",
        )
        terminal = state.source_terminal(SOURCE, "terminal-late-observed")
        self.assertTrue(terminal["closed"])
        self.assertIsNone(terminal["plan"])
        self.assertEqual(terminal["delta_count"], 0)
        self.assertIsNone(state.prepare_notice(SOURCE))
        status = state.status(SOURCE)
        self.assertEqual(status["pending_count"], 1)
        self.assertEqual(status["acknowledged_count"], 1)
        self.assertEqual(
            state.acknowledge_receipt(SOURCE, make_receipt(2), verified=True)[
                "status"
            ],
            "unread",
        )
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "source-wake.json"
            path.write_text(state.to_json(), encoding="utf-8")
            reloaded = wake.SourceWakeState.from_json(
                path.read_text(encoding="utf-8")
            )
        self.assertEqual(reloaded.status(SOURCE)["pending_count"], 1)
        self.assertIsNone(reloaded.prepare_notice(SOURCE))
        late_row = next(
            item
            for item in reloaded.to_dict()["receipts"]
            if item["job_id"] == make_receipt(2)["job_id"]
        )
        self.assertEqual(late_row["binding_generation"], GEN)
        self.assertIsNotNone(late_row["observed_in"])
        self.assertFalse(late_row["noticed"])
        self.assertTrue(reloaded.intake_receipt(SOURCE, make_receipt(3))["accepted"])
        second = reloaded.prepare_notice(SOURCE)
        self.assertEqual(second["count"], 1)
        self.assertEqual(second["receipts"][0]["job_id"], make_receipt(3)["job_id"])
        reloaded.consume_notice(SOURCE, second["notice_id"])
        reloaded.list_pending(SOURCE)
        self.assertEqual(
            reloaded.acknowledge_receipt(SOURCE, make_receipt(2), verified=True)[
                "status"
            ],
            "acknowledged",
        )
        self.assertEqual(reloaded.status(SOURCE)["pending_count"], 1)
        self.assertIsNone(reloaded.prepare_notice(SOURCE))


if __name__ == "__main__":
    unittest.main()
