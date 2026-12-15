from __future__ import annotations

import json
import sqlite3
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Barrier


SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))

import mika_mirror as mirror

PROJECT = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaac"
SOURCE_PROJECT = "petcrew-relay"
CARD = "workbench-example-receipt"
OTHER_CARD = "workbench-example-queue"
ISSUE = "01a00000-0000-7000-8000-62bedb97cd5b"
SESSION = "ses_000000000000abcdefghijklmN"
COMPLETION = "completion:" + "a" * 64
BINDING = "b" * 32
PRIVACY_MARKER = "SECRET_PROMPT_MARKER_9f31"
MISSING = object()


def make_card(**overrides):
    card = {
        "card_id": CARD,
        "project": SOURCE_PROJECT,
        "type": "task",
        "stage": "planned",
        "blocker": "",
        "next_action": "",
        "attention": "",
        "last_change": "",
        "done_when": "",
        "revision": "rev-0001",
    }
    card.update(overrides)
    return card


class FakeSource:
    def __init__(self, cards=None, failure=None):
        self.cards = dict(cards or {})
        self.failure = failure
        self.calls = []
        self.barrier = None

    def __call__(self, card_id):
        self.calls.append(card_id)
        if self.failure is not None:
            raise self.failure
        if self.barrier is not None:
            self.barrier.wait()
        return self.cards.get(card_id)


class FakeSink:
    def __init__(self, *, revision=7, managed=None, human=None, statuses=None):
        self.issue_id = ISSUE
        self.project = PROJECT
        self.revision = revision
        self.managed = dict(
            managed
            if managed is not None
            else {
                "status": "todo",
                "blocker": "",
                "next_action": "",
                "attention": "",
                "last_change": "",
                "done_when": "",
            }
        )
        self.human = dict(
            human
            if human is not None
            else {
                "title": "AT-3",
                "assignee_id": None,
                "priority": "normal",
                "description": "человеческое описание задачи",
            }
        )
        self.caps = {"atomic_revision_check": True, "no_start": True}
        self.statuses = set(statuses if statuses is not None else {"todo", "in_progress", "blocked", "in_review", "done"})
        self.capabilities_failure = None
        self.available = True
        self.apply_mode = "applied"
        self.unverified = False
        self.lookup_enabled = True
        self.lookup_result = None
        self.receipts = {}
        self.read_calls = 0
        self.apply_calls = []
        self.lookup_calls = []
        self.model_runs = 0
        self.assignments = 0
        self.on_apply = None
        self.on_lookup = None

    def capabilities(self):
        if self.capabilities_failure is not None:
            raise self.capabilities_failure
        return {**self.caps, "statuses": set(self.statuses)}

    def read(self, issue_id):
        self.read_calls += 1
        if not self.available:
            raise ConnectionError("sink unreachable")
        if issue_id != self.issue_id:
            return None
        return {
            "id": self.issue_id,
            "project": self.project,
            "revision": self.revision,
            "managed": dict(self.managed),
            "human": dict(self.human),
        }

    def apply(self, issue_id, expected_revision, managed, idempotency_key):
        self.apply_calls.append(
            {
                "issue_id": issue_id,
                "expected_revision": expected_revision,
                "managed": dict(managed),
                "idempotency_key": idempotency_key,
            }
        )
        if self.on_apply is not None:
            self.on_apply()
        if self.apply_mode == "raise":
            raise TimeoutError("sink timeout")
        if self.apply_mode == "write_then_raise":
            self._write(expected_revision, managed, idempotency_key)
            raise TimeoutError("crash after write")
        if self.apply_mode in {"conflict", "unavailable", "rejected", "uncertain"}:
            return {"outcome": self.apply_mode}
        self._write(expected_revision, managed, idempotency_key)
        response = {
            "outcome": "applied",
            "id": self.issue_id,
            "project": self.project,
            "revision": self.revision,
            "managed": dict(self.managed),
            "human": dict(self.human),
        }
        if self.unverified:
            response["managed"] = {"status": "неожиданное значение"}
        return response

    def lookup(self, idempotency_key):
        self.lookup_calls.append(idempotency_key)
        if not self.lookup_enabled:
            raise RuntimeError("lookup unavailable")
        if self.on_lookup is not None:
            hook, self.on_lookup = self.on_lookup, None
            hook()
        if self.lookup_result is None:
            receipt = self.receipts.get(idempotency_key)
            if receipt is None:
                return {"status": "absent"}
            return dict(receipt)
        return dict(self.lookup_result)

    def _write(self, expected_revision, managed, idempotency_key=None):
        if expected_revision != self.revision:
            return
        self.revision += 1
        self.managed.update(managed)
        if idempotency_key is not None:
            self.receipts[idempotency_key] = {
                "status": "applied",
                "id": self.issue_id,
                "project": self.project,
                "revision": self.revision,
                "managed": dict(self.managed),
                "human": dict(self.human),
                "idempotency_key": idempotency_key,
            }


class MirrorTestCase(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.state_path = str(self.root / "mika-mirror.sqlite3")
        self.source = FakeSource({CARD: make_card()})
        self.sink = FakeSink()
        self.config = {
            "project": PROJECT,
            "source_project": SOURCE_PROJECT,
            "cards": {CARD: {"issue_id": ISSUE}},
            "sessions": {SESSION: CARD},
        }

    def engine(self, *, state_path=None, config=None, source=MISSING, sink=MISSING):
        return mirror.MirrorEngine(
            state_path=state_path or self.state_path,
            config=config if config is not None else self.config,
            source_loader=self.source if source is MISSING else source,
            sink=self.sink if sink is MISSING else sink,
        )

    def stage_event(self, **overrides):
        event = {
            "kind": "stage_projection",
            "card_id": CARD,
            "project": SOURCE_PROJECT,
            "source_revision": "rev-0001",
        }
        event.update(overrides)
        return event

    def technical_event(self, **overrides):
        event = {
            "kind": "technical_activity",
            "card_id": CARD,
            "project": SOURCE_PROJECT,
            "binding_generation": BINDING,
            "completion_id": COMPLETION,
            "phase": "completed",
            "session_id": SESSION,
        }
        event.update(overrides)
        return event

    def rows(self, path=None):
        target = Path(path or self.state_path)
        if not target.exists():
            return []
        connection = sqlite3.connect(str(target))
        try:
            return [
                tuple(row)
                for row in connection.execute(
                    "SELECT dedupe_key, state, error_class, error_type FROM projections ORDER BY dedupe_key"
                )
            ]
        finally:
            connection.close()

    def state_of(self, dedupe_key):
        matches = [row[1] for row in self.rows() if row[0] == dedupe_key]
        return matches[0] if matches else None

    def snapshot(self, dedupe_key):
        connection = sqlite3.connect(self.state_path)
        connection.row_factory = sqlite3.Row
        try:
            return connection.execute(
                "SELECT * FROM projections WHERE dedupe_key = ?", (dedupe_key,)
            ).fetchone()
        finally:
            connection.close()

    def row_record(self, dedupe_key):
        record = self.snapshot(dedupe_key)
        return dict(record) if record is not None else None

    def baselines(self):
        connection = sqlite3.connect(self.state_path)
        try:
            return [
                tuple(row)
                for row in connection.execute(
                    "SELECT card_id, kind, managed_json, issue_revision FROM baselines"
                )
            ]
        finally:
            connection.close()


class NormalProjectionTests(MirrorTestCase):
    def test_normal_semantic_stage_and_blocker_projection(self):
        self.source.cards[CARD] = make_card(stage="planned", blocker="ждём приёмку", next_action="сверить AT-3")
        engine = self.engine()
        result = engine.accept(self.stage_event())
        self.assertEqual(result["status"], "accepted")
        self.assertEqual(
            result["dedupe_key"],
            f"semantic:{CARD}:rev-0001:stage_projection",
        )
        report = engine.deliver_batch("event")
        self.assertEqual(report["considered"], 1)
        self.assertEqual(report["applied"], 1)
        self.assertEqual(report["acked"], 1)
        self.assertEqual(report["conflict"], 0)
        self.assertEqual(self.sink.read_calls, 1)
        self.assertEqual(len(self.sink.apply_calls), 1)
        self.assertEqual(self.sink.managed["status"], "todo")
        self.assertEqual(self.sink.managed["blocker"], "ждём приёмку")
        self.assertEqual(self.sink.managed["next_action"], "сверить AT-3")
        self.assertEqual(engine.inspect_pending(), [])
        self.assertEqual(self.rows()[0][1], "acked")

    def test_explicit_source_done_projects_accepted_stage(self):
        self.source.cards[CARD] = make_card(stage="done", revision="rev-0009", done_when="лист приёмки подписан")
        engine = self.engine()
        result = engine.accept(self.stage_event(source_revision="rev-0009"))
        self.assertEqual(result["status"], "accepted")
        report = engine.deliver_batch("event")
        self.assertEqual(report["acked"], 1)
        self.assertEqual(self.sink.managed["status"], "done")
        self.assertEqual(self.sink.managed["done_when"], "лист приёмки подписан")
        self.assertEqual(len(self.sink.apply_calls), 1)

    def test_relay_terminal_technical_activity_never_sets_done(self):
        self.source.cards[CARD] = make_card(stage="working", revision="rev-0004")
        self.sink.managed["status"] = "in_progress"
        engine = self.engine()
        accepted = engine.accept(self.technical_event())
        self.assertEqual(accepted["status"], "accepted")
        report = engine.deliver_batch("event")
        self.assertEqual(report["acked"], 1)
        applied = self.sink.apply_calls[0]["managed"]
        self.assertEqual(set(applied), {"technical_phase"})
        self.assertEqual(applied["technical_phase"], "completed")
        self.assertEqual(self.sink.managed["status"], "in_progress")
        self.assertNotEqual(self.sink.managed["status"], "done")
        self.assertEqual(self.sink.model_runs, 0)

    def test_unknown_stage_and_non_task_card_are_held_unsupported(self):
        self.source.cards[CARD] = make_card(stage="exploring")
        engine = self.engine()
        held = engine.accept(self.stage_event())
        self.assertEqual(held["status"], "unsupported")
        self.assertEqual(held["reason"], "unsupported_stage")
        self.source.cards[CARD] = make_card(type="project", stage="planned", revision="rev-0002")
        second = engine.accept(self.stage_event(source_revision="rev-0002"))
        self.assertEqual(second["status"], "unsupported")
        self.assertEqual(second["reason"], "unsupported_card_type")
        self.assertEqual(len(self.rows()), 2)
        report = engine.deliver_batch("manual")
        self.assertEqual(report["considered"], 0)
        self.assertEqual(self.sink.read_calls, 0)
        self.assertEqual(self.sink.apply_calls, [])


class IdentityAndRevisionTests(MirrorTestCase):
    def test_identity_rejections_have_zero_side_effects(self):
        cases = {
            "absent_route": (self.stage_event(card_id=OTHER_CARD), dict(self.config)),
            "invalid_event": ({"kind": "stage_projection", "card_id": CARD}, dict(self.config)),
            "foreign_project": (self.stage_event(project="petcrew"), dict(self.config)),
            "unmapped_session": (self.technical_event(session_id="ses_unmapped_value"), dict(self.config)),
        }
        for name, (event, config) in cases.items():
            with self.subTest(name=name):
                path = str(self.root / f"{name}.sqlite3")
                sink = FakeSink()
                engine = self.engine(state_path=path, config=config, sink=sink)
                result = engine.accept(event)
                self.assertEqual(result["status"], "rejected", name)
                self.assertEqual(result["reason"], name if name != "invalid_event" else "invalid_event")
                self.assertEqual(self.rows(path), [])
                self.assertEqual(sink.read_calls, 0)
                self.assertEqual(sink.apply_calls, [])

    def test_ambiguous_and_duplicate_mappings_are_rejected(self):
        ambiguous = {
            "project": PROJECT,
            "source_project": SOURCE_PROJECT,
            "cards": {CARD: {"issue_id": [ISSUE, "other"]}},
        }
        duplicate = {
            "project": PROJECT,
            "source_project": SOURCE_PROJECT,
            "cards": {CARD: {"issue_id": ISSUE}, OTHER_CARD: {"issue_id": ISSUE}},
        }
        for name, config, reason in (
            ("ambiguous", ambiguous, "ambiguous_mapping"),
            ("duplicate", duplicate, "duplicate_mapping"),
        ):
            with self.subTest(name=name):
                path = str(self.root / f"{name}.sqlite3")
                sink = FakeSink()
                engine = self.engine(state_path=path, config=config, sink=sink)
                result = engine.accept(self.stage_event())
                self.assertEqual(result["status"], "rejected")
                self.assertEqual(result["reason"], reason)
                self.assertEqual(self.rows(path), [])
                self.assertEqual(sink.read_calls, 0)

    def test_foreign_source_card_project_is_rejected(self):
        self.source.cards[CARD] = make_card(project="petcrew")
        engine = self.engine()
        result = engine.accept(self.stage_event())
        self.assertEqual(result["status"], "rejected")
        self.assertEqual(result["reason"], "foreign_project")
        self.assertEqual(self.rows(), [])
        self.assertEqual(self.sink.read_calls, 0)

    def test_unknown_card_and_unavailable_source_fail_closed(self):
        engine = self.engine(source=FakeSource({}))
        missing = engine.accept(self.stage_event())
        self.assertEqual(missing["reason"], "unknown_card")
        failing = self.engine(source=FakeSource(failure=RuntimeError("loader down")))
        unavailable = failing.accept(self.stage_event())
        self.assertEqual(unavailable["reason"], "source_unavailable")
        no_loader = mirror.MirrorEngine(
            state_path=str(self.root / "no-loader.sqlite3"),
            config=self.config,
            source_loader=None,
            sink=self.sink,
        )
        self.assertEqual(no_loader.accept(self.stage_event())["reason"], "source_unavailable")
        self.assertEqual(self.rows(str(self.root / "no-loader.sqlite3")), [])

    def test_stale_source_revision_yields_zero_sink_writes(self):
        self.source.cards[CARD] = make_card(revision="rev-0002")
        engine = self.engine()
        result = engine.accept(self.stage_event(source_revision="rev-0001"))
        self.assertEqual(result["status"], "stale")
        self.assertEqual(self.rows(), [])
        report = engine.deliver_batch("event")
        self.assertEqual(report["considered"], 0)
        self.assertEqual(self.sink.read_calls, 0)
        self.assertEqual(self.sink.apply_calls, [])

    def test_duplicate_after_engine_restart_is_idempotent(self):
        engine = self.engine()
        self.assertEqual(engine.accept(self.stage_event())["status"], "accepted")
        self.assertEqual(engine.deliver_batch("event")["acked"], 1)
        loader_calls = len(self.source.calls)
        restarted = self.engine()
        duplicate = restarted.accept(self.stage_event())
        self.assertEqual(duplicate["status"], "duplicate")
        self.assertEqual(len(self.source.calls), loader_calls)
        report = restarted.deliver_batch("event")
        self.assertEqual(report["considered"], 0)
        self.assertEqual(len(self.rows()), 1)
        self.assertEqual(self.sink.read_calls, 1)
        self.assertEqual(len(self.sink.apply_calls), 1)


class ConflictAndOfflineTests(MirrorTestCase):
    def test_human_managed_edit_is_retained_as_conflict(self):
        engine = self.engine()
        self.assertEqual(engine.accept(self.stage_event())["status"], "accepted")
        self.assertEqual(engine.deliver_batch("event")["acked"], 1)
        self.sink.revision += 1
        self.sink.managed["blocker"] = "блокер изменён человеком"
        self.source.cards[CARD] = make_card(stage="planned", blocker="", revision="rev-0002")
        self.assertEqual(
            engine.accept(self.stage_event(source_revision="rev-0002"))["status"],
            "accepted",
        )
        report = engine.deliver_batch("event")
        self.assertEqual(report["conflict"], 1)
        self.assertEqual(report["applied"], 0)
        self.assertEqual(len(self.sink.apply_calls), 1)
        self.assertEqual(self.sink.managed["blocker"], "блокер изменён человеком")
        conflicts = [row for row in self.rows() if row[1] == "conflict"]
        self.assertEqual(len(conflicts), 1)
        self.assertEqual(conflicts[0][2], "human_managed_conflict")

    def test_revision_conflict_is_retained_without_destructive_retry(self):
        self.sink.apply_mode = "conflict"
        engine = self.engine()
        engine.accept(self.stage_event())
        report = engine.deliver_batch("event")
        self.assertEqual(report["conflict"], 1)
        self.assertEqual(len(self.sink.apply_calls), 1)
        retry = engine.deliver_batch("manual")
        self.assertEqual(retry["considered"], 0)
        self.assertEqual(len(self.sink.apply_calls), 1)
        self.assertEqual(self.rows()[0][1], "conflict")
        self.assertEqual(self.rows()[0][2], "revision_conflict")

    def test_offline_retention_then_reconnect_delivery(self):
        self.sink.available = False
        engine = self.engine()
        engine.accept(self.stage_event())
        first = engine.deliver_batch("event")
        self.assertEqual(first["offline"], 1)
        self.assertEqual(self.rows()[0][1], "pending_offline")
        second = engine.deliver_batch("event")
        self.assertEqual(second["offline"], 1)
        self.assertEqual(self.sink.apply_calls, [])
        self.sink.available = True
        third = engine.deliver_batch("reconnect")
        self.assertEqual(third["acked"], 1)
        self.assertEqual(third["applied"], 1)
        self.assertEqual(len(self.sink.apply_calls), 1)
        self.assertEqual(self.rows()[0][1], "acked")

    def test_foreign_issue_project_is_conflict_with_zero_writes(self):
        self.sink.project = "00000000-0000-0000-0000-000000000000"
        engine = self.engine()
        engine.accept(self.stage_event())
        report = engine.deliver_batch("event")
        self.assertEqual(report["conflict"], 1)
        self.assertEqual(self.sink.apply_calls, [])
        self.assertEqual(self.rows()[0][2], "foreign_issue_project")


class CapabilityTests(MirrorTestCase):
    def test_missing_capability_retains_with_zero_reads_and_writes(self):
        self.sink.caps = {"atomic_revision_check": False, "no_start": True}
        engine = self.engine()
        engine.accept(self.stage_event())
        report = engine.deliver_batch("event")
        self.assertEqual(report["unsupported_capability"], 1)
        self.assertEqual(self.sink.read_calls, 0)
        self.assertEqual(self.sink.apply_calls, [])
        blocked = engine.deliver_batch("event")
        self.assertEqual(blocked["considered"], 0)
        self.sink.caps = {"atomic_revision_check": True, "no_start": True}
        recovered = engine.deliver_batch("manual")
        self.assertEqual(recovered["acked"], 1)
        self.assertEqual(len(self.sink.apply_calls), 1)

    def test_failing_capability_declaration_fails_closed(self):
        self.sink.capabilities_failure = RuntimeError("capabilities unavailable")
        engine = self.engine()
        engine.accept(self.stage_event())
        report = engine.deliver_batch("event")
        self.assertEqual(report["unsupported_capability"], 1)
        self.assertEqual(self.rows()[0][2], "capability_error")
        self.assertEqual(self.sink.read_calls, 0)
        self.assertEqual(self.sink.apply_calls, [])

    def test_unsupported_target_status_retains_without_writes(self):
        self.sink.statuses = {"todo", "blocked"}
        self.source.cards[CARD] = make_card(stage="working")
        engine = self.engine()
        engine.accept(self.stage_event())
        report = engine.deliver_batch("event")
        self.assertEqual(report["unsupported_status"], 1)
        self.assertEqual(self.sink.read_calls, 0)
        self.assertEqual(self.sink.apply_calls, [])
        self.assertEqual(self.rows()[0][1], "unsupported")

    def test_sink_without_transport_is_reported_and_touches_nothing(self):
        engine = self.engine(sink=None)
        self.assertEqual(engine.accept(self.stage_event())["status"], "accepted")
        report = engine.deliver_batch("reconnect")
        self.assertTrue(report["transport_missing"])
        self.assertEqual(report["considered"], 0)
        self.assertEqual(self.rows()[0][1], "pending")
        self.assertEqual(self.sink.read_calls, 0)


class UncertainApplyTests(MirrorTestCase):
    def test_crash_after_apply_is_resolved_by_lookup_without_resend(self):
        self.sink.apply_mode = "write_then_raise"
        engine = self.engine()
        engine.accept(self.stage_event())
        report = engine.deliver_batch("event")
        self.assertEqual(report["uncertain"], 1)
        self.assertEqual(len(self.sink.apply_calls), 1)
        self.assertEqual(self.rows()[0][1], "delivery_uncertain")
        blocked = engine.deliver_batch("event")
        self.assertEqual(blocked["considered"], 0)
        self.assertEqual(len(self.sink.apply_calls), 1)
        key = self.rows()[0][0]
        result = engine.resolve_uncertain(key)
        self.assertEqual(result["status"], "acked")
        self.assertEqual(len(self.sink.lookup_calls), 1)
        self.assertEqual(len(self.sink.apply_calls), 1)
        self.assertEqual(self.rows()[0][1], "acked")
        self.assertEqual(engine.inspect_pending(), [])

    def test_uncertain_without_write_resends_exactly_once_after_absent_lookup(self):
        self.sink.apply_mode = "uncertain"
        engine = self.engine()
        engine.accept(self.stage_event())
        self.assertEqual(engine.deliver_batch("event")["uncertain"], 1)
        key = self.rows()[0][0]
        self.sink.lookup_result = {"status": "absent"}
        self.assertEqual(engine.resolve_uncertain(key)["status"], "pending")
        self.assertEqual(self.rows()[0][1], "pending")
        self.sink.apply_mode = "applied"
        report = engine.deliver_batch("manual")
        self.assertEqual(report["acked"], 1)
        self.assertEqual(len(self.sink.apply_calls), 2)
        self.assertEqual(self.rows()[0][1], "acked")

    def test_unavailable_lookup_keeps_the_row_uncertain(self):
        self.sink.apply_mode = "raise"
        self.sink.lookup_enabled = False
        engine = self.engine()
        engine.accept(self.stage_event())
        self.assertEqual(engine.deliver_batch("event")["uncertain"], 1)
        key = self.rows()[0][0]
        self.assertEqual(engine.resolve_uncertain(key)["status"], "lookup_unavailable")
        self.assertEqual(engine.resolve_uncertain("missing:key")["status"], "not_uncertain")
        self.assertEqual(self.rows()[0][1], "delivery_uncertain")
        self.assertEqual(len(self.sink.apply_calls), 1)

    def test_unverifiable_apply_response_is_kept_uncertain(self):
        self.sink.unverified = True
        engine = self.engine()
        engine.accept(self.stage_event())
        report = engine.deliver_batch("event")
        self.assertEqual(report["uncertain"], 1)
        self.assertEqual(self.rows()[0][2], "unverified_apply")
        self.assertEqual(self.rows()[0][1], "delivery_uncertain")


class ContractBoundsTests(MirrorTestCase):
    def test_intent_is_persisted_before_the_sink_apply_call(self):
        observed = {}

        def probe():
            connection = sqlite3.connect(self.state_path)
            try:
                row = connection.execute(
                    "SELECT state, expected_issue_revision, attempts FROM projections"
                ).fetchone()
                observed["state"], observed["revision"], observed["attempts"] = row
            finally:
                connection.close()

        self.sink.on_apply = probe
        engine = self.engine()
        engine.accept(self.stage_event())
        engine.deliver_batch("event")
        self.assertEqual(observed["state"], "delivery_uncertain")
        self.assertEqual(observed["revision"], 7)
        self.assertEqual(observed["attempts"], 1)
        self.assertEqual(self.rows()[0][1], "acked")

    def test_privacy_allowlist_and_text_bounds(self):
        self.source.cards[CARD] = make_card(
            stage="planned",
            blocker="Б" * 3000,
            secret_token=PRIVACY_MARKER,
        )
        engine = self.engine()
        engine.accept(
            self.stage_event(
                prompt=PRIVACY_MARKER,
                body=PRIVACY_MARKER,
                transcript=PRIVACY_MARKER,
                command=PRIVACY_MARKER,
                environment=PRIVACY_MARKER,
                credential=PRIVACY_MARKER,
            )
        )
        engine.deliver_batch("event")
        raw = self.state_path and Path(self.state_path).read_bytes()
        self.assertNotIn(PRIVACY_MARKER.encode("utf-8"), raw)
        connection = sqlite3.connect(self.state_path)
        try:
            managed_json, error_class, error_type = connection.execute(
                "SELECT managed_json, error_class, error_type FROM projections"
            ).fetchone()
        finally:
            connection.close()
        managed = json.loads(managed_json)
        self.assertEqual(
            set(managed),
            {"status", "blocker", "next_action", "attention", "last_change", "done_when"},
        )
        self.assertEqual(len(managed["blocker"]), mirror.MAX_TEXT)
        self.assertNotIn(PRIVACY_MARKER, error_class + error_type)
        self.assertEqual(len(self.sink.managed["blocker"]), mirror.MAX_TEXT)

    def test_human_fields_preserved_and_no_model_run_or_assignment(self):
        before = dict(self.sink.human)
        engine = self.engine()
        engine.accept(self.stage_event())
        engine.deliver_batch("event")
        self.assertEqual(self.sink.human, before)
        self.assertEqual(self.sink.model_runs, 0)
        self.assertEqual(self.sink.assignments, 0)
        applied = self.sink.apply_calls[0]
        self.assertNotIn("assignee_id", applied["managed"])
        self.assertNotIn("title", applied["managed"])
        self.assertNotIn("description", applied["managed"])
        self.assertNotIn("priority", applied["managed"])

    def test_empty_batch_and_reconnect_trigger_zero_work(self):
        engine = self.engine()
        first = engine.deliver_batch("event")
        second = engine.deliver_batch("reconnect")
        self.assertEqual(first["considered"], 0)
        self.assertEqual(second["considered"], 0)
        self.assertEqual(self.sink.read_calls, 0)
        self.assertEqual(self.sink.apply_calls, [])
        self.assertEqual(self.source.calls, [])
        with self.assertRaises(ValueError):
            engine.deliver_batch("timer")

    def test_malformed_events_are_rejected_without_rows(self):
        engine = self.engine()
        cases = [
            None,
            "stage_projection",
            {"kind": "unknown", "card_id": CARD},
            {"kind": "stage_projection", "card_id": CARD},
            self.stage_event(source_revision=None),
            self.technical_event(phase=None),
            self.technical_event(binding_generation=None),
            self.technical_event(session_id=42),
        ]
        for event in cases:
            with self.subTest(event=repr(event)[:60]):
                result = engine.accept(event)
                self.assertEqual(result["status"], "rejected")
                self.assertEqual(result["reason"], "invalid_event")
        self.assertEqual(self.rows(), [])
        self.assertEqual(self.sink.read_calls, 0)

    def test_module_declares_no_background_or_external_runtime(self):
        source_text = Path(mirror.__file__).read_text(encoding="utf-8")
        for banned in (
            "subprocess",
            "urllib",
            "socket",
            "threading",
            "multiprocessing",
            "requests",
            "http.client",
            "time.sleep",
            "os.system",
            "__import__",
            "webhook",
        ):
            self.assertNotIn(banned, source_text, banned)


class DeliveryFreshnessTests(MirrorTestCase):
    def test_source_change_while_pending_is_superseded_without_writes(self):
        engine = self.engine()
        self.assertEqual(engine.accept(self.stage_event())["status"], "accepted")
        self.source.cards[CARD] = make_card(revision="rev-0002", stage="working")
        report = engine.deliver_batch("reconnect")
        self.assertEqual(report["considered"], 1)
        self.assertEqual(report.get("superseded"), 1)
        self.assertEqual(report["applied"], 0)
        self.assertEqual(self.sink.read_calls, 0)
        self.assertEqual(self.sink.apply_calls, [])
        row = self.rows()[0]
        self.assertEqual(row[1], "superseded")
        self.assertEqual(row[2], "source_superseded")
        for trigger in ("event", "reconnect", "manual"):
            self.assertEqual(engine.deliver_batch(trigger)["considered"], 0, trigger)
        self.assertEqual(len(self.sink.apply_calls), 0)

    def test_source_unavailable_during_delivery_keeps_pending_zero_sink_calls(self):
        engine = self.engine()
        self.assertEqual(engine.accept(self.stage_event())["status"], "accepted")
        self.source.failure = RuntimeError("loader down")
        report = engine.deliver_batch("event")
        self.assertEqual(report.get("source_unavailable"), 1)
        self.assertEqual(self.sink.read_calls, 0)
        self.assertEqual(self.sink.apply_calls, [])
        row = self.rows()[0]
        self.assertEqual(row[1], "pending")
        self.assertEqual(row[2], "source_unavailable")
        self.source.failure = None
        recovered = engine.deliver_batch("manual")
        self.assertEqual(recovered["acked"], 1)
        self.assertEqual(len(self.sink.apply_calls), 1)


class LookupProofTests(MirrorTestCase):
    def test_foreign_lookup_receipt_is_not_acked(self):
        self.sink.apply_mode = "write_then_raise"
        engine = self.engine()
        receipt = engine.accept(self.stage_event())
        engine.deliver_batch("event")
        self.assertEqual(self.rows()[0][1], "delivery_uncertain")
        self.sink.lookup_result = dict(
            status="applied", id="foreign-issue", project="foreign-project"
        )
        result = engine.resolve_uncertain(receipt["dedupe_key"])
        self.assertNotEqual(result.get("status"), "acked")
        self.assertEqual(self.rows()[0][1], "delivery_uncertain")
        self.assertEqual(len(self.sink.apply_calls), 1)

    def test_sparse_applied_lookup_never_closes_evidence(self):
        self.sink.apply_mode = "write_then_raise"
        engine = self.engine()
        receipt = engine.accept(self.stage_event())
        engine.deliver_batch("event")
        self.sink.lookup_result = {"status": "applied"}
        result = engine.resolve_uncertain(receipt["dedupe_key"])
        self.assertNotEqual(result.get("status"), "acked")
        self.assertEqual(self.rows()[0][1], "delivery_uncertain")
        self.assertEqual(len(self.sink.apply_calls), 1)

    def test_lookup_proof_requires_exact_receipt_fields(self):
        self.sink.apply_mode = "write_then_raise"
        engine = self.engine()
        receipt = engine.accept(self.stage_event())
        engine.deliver_batch("event")
        key = receipt["dedupe_key"]
        base = {
            "status": "applied",
            "idempotency_key": key,
            "id": ISSUE,
            "project": PROJECT,
            "managed": dict(self.sink.managed),
            "revision": 8,
        }
        mutated = {
            "missing_key": {name: value for name, value in base.items() if name != "idempotency_key"},
            "foreign_key": {**base, "idempotency_key": "semantic:foreign-card:rev-0001:stage_projection"},
            "foreign_id": {**base, "id": "foreign-issue"},
            "foreign_project": {**base, "project": "foreign-project"},
            "missing_managed": {name: value for name, value in base.items() if name != "managed"},
            "equal_revision": {**base, "revision": 7},
            "lower_revision": {**base, "revision": 6},
            "boolean_revision": {**base, "revision": True},
        }
        for name, payload in mutated.items():
            with self.subTest(name=name):
                self.sink.lookup_result = payload
                result = engine.resolve_uncertain(key)
                self.assertNotEqual(result.get("status"), "acked", name)
                self.assertEqual(self.rows()[0][1], "delivery_uncertain", name)
                self.assertEqual(len(self.sink.apply_calls), 1, name)
        self.sink.lookup_result = None
        final = engine.resolve_uncertain(key)
        self.assertEqual(final["status"], "acked")
        self.assertEqual(self.rows()[0][1], "acked")
        self.assertEqual(len(self.sink.apply_calls), 1)


class ConcurrentDeliveryTests(MirrorTestCase):
    def test_parallel_delivery_has_one_winner_and_one_apply(self):
        barrier = Barrier(2, timeout=5)

        class InterleavedSink(FakeSink):
            def read(self, issue_id):
                snapshot = super().read(issue_id)
                barrier.wait()
                return snapshot

        sink = InterleavedSink()
        engine = self.engine(sink=sink)
        self.assertEqual(engine.accept(self.stage_event())["status"], "accepted")
        with ThreadPoolExecutor(max_workers=2) as pool:
            results = list(pool.map(lambda _: engine.deliver_batch("event"), range(2)))
        self.assertEqual(len(sink.apply_calls), 1)
        winners = [report for report in results if report["applied"] == 1]
        self.assertEqual(len(winners), 1)
        rows = self.rows()
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0][1], "acked")
        connection = sqlite3.connect(self.state_path)
        try:
            attempts, applied_revision = connection.execute(
                "SELECT attempts, applied_revision FROM projections"
            ).fetchone()
        finally:
            connection.close()
        self.assertEqual(attempts, 1)
        self.assertIsNotNone(applied_revision)

    def test_concurrent_duplicate_accept_returns_one_row_and_duplicate(self):
        barrier = Barrier(2, timeout=5)
        source = FakeSource({CARD: make_card()})
        source.barrier = barrier
        engine = self.engine(source=source)
        with ThreadPoolExecutor(max_workers=2) as pool:
            results = list(pool.map(lambda _: engine.accept(self.stage_event()), range(2)))
        statuses = sorted(result["status"] for result in results)
        self.assertEqual(statuses, ["accepted", "duplicate"])
        keys = {result["dedupe_key"] for result in results}
        self.assertEqual(keys, {f"semantic:{CARD}:rev-0001:stage_projection"})
        rows = self.rows()
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0][1], "pending")
        connection = sqlite3.connect(self.state_path)
        try:
            managed_json = connection.execute(
                "SELECT managed_json FROM projections"
            ).fetchone()[0]
        finally:
            connection.close()
        self.assertEqual(json.loads(managed_json)["status"], "todo")


class AttemptOwnershipTests(MirrorTestCase):
    def test_late_verified_ack_cannot_close_newer_attempt(self):
        engine = self.engine()
        key = engine.accept(self.stage_event())["dedupe_key"]
        old_row = self.snapshot(key)
        expected_revision = self.sink.revision
        self.sink.apply_mode = "write_then_raise"
        self.assertEqual(engine.deliver_batch("event")["uncertain"], 1)
        old_response = dict(
            outcome="applied",
            id=ISSUE,
            project=PROJECT,
            revision=self.sink.revision,
            managed=dict(self.sink.managed),
            human=dict(self.sink.human),
        )
        verified = engine._verify_applied(
            old_response, old_row, expected_revision, engine._managed(old_row), self.sink.human
        )[0]
        self.assertTrue(verified)
        self.sink.lookup_result = {"status": "absent"}
        self.assertEqual(engine.resolve_uncertain(key)["status"], "pending")
        self.assertEqual(engine.deliver_batch("event")["uncertain"], 1)
        before = self.row_record(key)
        with engine._db() as connection:
            bucket = engine._ack(connection, old_row, old_response)
        after = self.row_record(key)
        self.assertEqual(bucket, ("uncertain", False))
        self.assertEqual(before, after)
        self.assertEqual(after["state"], "delivery_uncertain")
        self.assertEqual(after["attempts"], 2)
        self.assertEqual(self.baselines(), [])

    def test_late_retain_cannot_clobber_newer_attempt(self):
        engine = self.engine()
        key = engine.accept(self.stage_event())["dedupe_key"]
        old_row = self.snapshot(key)
        self.sink.apply_mode = "uncertain"
        self.assertEqual(engine.deliver_batch("event")["uncertain"], 1)
        self.sink.lookup_result = {"status": "absent"}
        self.assertEqual(engine.resolve_uncertain(key)["status"], "pending")
        pending_newer = self.row_record(key)
        self.assertEqual(pending_newer["state"], "pending")
        self.assertEqual(pending_newer["attempts"], 1)
        with engine._db() as connection:
            stale_pre_claim = engine._retain(
                connection,
                old_row,
                mirror.STATE_OFFLINE,
                "read_unavailable",
                expected_state=old_row["state"],
                expected_attempts=old_row["attempts"],
            )
        self.assertEqual(stale_pre_claim, ("uncertain", False))
        self.assertEqual(self.row_record(key), pending_newer)
        self.assertEqual(engine.deliver_batch("event")["uncertain"], 1)
        owned = self.row_record(key)
        self.assertEqual(owned["state"], "delivery_uncertain")
        self.assertEqual(owned["attempts"], 2)
        with engine._db() as connection:
            stale_post_claim = engine._retain(
                connection,
                old_row,
                mirror.STATE_UNCERTAIN,
                "uncertain_apply",
                expected_state=mirror.STATE_UNCERTAIN,
                expected_attempts=old_row["attempts"] + 1,
            )
            stale_pre_again = engine._retain(
                connection,
                old_row,
                mirror.STATE_OFFLINE,
                "read_unavailable",
                expected_state=mirror.STATE_UNCERTAIN,
                expected_attempts=old_row["attempts"],
            )
        self.assertEqual(stale_post_claim, ("uncertain", False))
        self.assertEqual(stale_pre_again, ("uncertain", False))
        self.assertEqual(self.row_record(key), owned)

    def test_stale_applied_lookup_preserves_newer_attempt(self):
        engine = self.engine()
        key = engine.accept(self.stage_event())["dedupe_key"]
        self.sink.apply_mode = "write_then_raise"
        self.assertEqual(engine.deliver_batch("event")["uncertain"], 1)

        def newer_attempt():
            self.sink.lookup_result = {"status": "absent"}
            self.assertEqual(engine.resolve_uncertain(key)["status"], "pending")
            self.assertEqual(engine.deliver_batch("event")["uncertain"], 1)
            self.sink.lookup_result = None

        self.sink.on_lookup = newer_attempt
        result = engine.resolve_uncertain(key)
        self.assertNotEqual(result.get("status"), "acked")
        record = self.row_record(key)
        self.assertEqual(record["state"], "delivery_uncertain")
        self.assertEqual(record["attempts"], 2)
        self.assertEqual(self.baselines(), [])
        self.sink.on_lookup = None
        final = engine.resolve_uncertain(key)
        self.assertEqual(final["status"], "acked")
        self.assertEqual(self.row_record(key)["state"], "acked")
        self.assertEqual(len(self.sink.apply_calls), 2)

    def test_stale_absent_lookup_preserves_newer_attempt(self):
        engine = self.engine()
        key = engine.accept(self.stage_event())["dedupe_key"]
        self.sink.apply_mode = "uncertain"
        self.assertEqual(engine.deliver_batch("event")["uncertain"], 1)
        self.sink.lookup_result = {"status": "absent"}

        def newer_attempt():
            self.assertEqual(engine.resolve_uncertain(key)["status"], "pending")
            self.assertEqual(engine.deliver_batch("event")["uncertain"], 1)
            self.sink.lookup_result = {"status": "absent"}

        self.sink.on_lookup = newer_attempt
        result = engine.resolve_uncertain(key)
        record = self.row_record(key)
        self.assertEqual(result["status"], "not_uncertain")
        self.assertEqual(record["state"], "delivery_uncertain")
        self.assertEqual(record["attempts"], 2)
        self.sink.on_lookup = None
        self.sink.lookup_result = {"status": "absent"}
        self.assertEqual(engine.resolve_uncertain(key)["status"], "pending")
        self.assertEqual(self.row_record(key)["state"], "pending")
        self.assertEqual(self.row_record(key)["attempts"], 2)


class ExactBatchTargetTests(MirrorTestCase):
    def test_exact_current_revision_preserves_older_offline_row(self):
        engine = self.engine()
        old = engine.accept(self.stage_event())["dedupe_key"]
        self.sink.available = False
        engine.deliver_batch("event", limit=1)
        before = self.row_record(old)
        self.source.cards[CARD] = make_card(stage="waiting", revision="rev-0002")
        self.sink.available = True
        key = engine.accept(self.stage_event(source_revision="rev-0002"))["dedupe_key"]
        report = engine.deliver_batch("event", limit=1, dedupe_key=key)
        self.assertEqual((report["considered"], report["applied"]), (1, 1))
        self.assertEqual(self.state_of(key), "acked")
        self.assertEqual(self.row_record(key)["attempts"], 1)
        self.assertEqual(self.row_record(old), before)
        self.assertEqual(self.sink.managed["status"], "blocked")
        self.assertEqual(len(self.sink.apply_calls), 1)

    def test_exact_current_card_ignores_pending_other_card(self):
        self.source.cards[OTHER_CARD] = make_card(card_id=OTHER_CARD)
        config = {**self.config, "cards": {**self.config["cards"], OTHER_CARD: "other-issue"}}
        engine = self.engine(config=config)
        old = engine.accept(self.stage_event(card_id=OTHER_CARD))["dedupe_key"]
        before = self.row_record(old)
        self.source.cards[CARD] = make_card(stage="working")
        key = engine.accept(self.stage_event())["dedupe_key"]
        report = engine.deliver_batch("event", limit=1, dedupe_key=key)
        self.assertEqual((report["considered"], report["applied"]), (1, 1))
        self.assertEqual(self.row_record(old), before)
        self.assertEqual(self.sink.read_calls, 1)
        self.assertEqual(self.sink.apply_calls[0]["issue_id"], ISSUE)

    def test_invalid_absent_acked_and_zero_limit_keys_perform_zero_callbacks(self):
        engine = self.engine()
        key = engine.accept(self.stage_event())["dedupe_key"]
        before = self.row_record(key)
        source_calls = list(self.source.calls)
        for invalid in ("", [], 1, "x" * 865, "has space", "key' OR 1=1"):
            report = engine.deliver_batch("event", limit=1, dedupe_key=invalid)
            self.assertEqual(report["considered"], 0)
            self.assertTrue(report["invalid_key"])
        self.assertEqual(engine.deliver_batch("event", dedupe_key="absent-key")["considered"], 0)
        self.assertEqual(engine.deliver_batch("event", limit=0, dedupe_key=key)["considered"], 0)
        self.assertEqual(self.source.calls, source_calls)
        self.assertEqual(self.row_record(key), before)
        self.assertEqual(self.sink.read_calls, 0)
        self.assertEqual(self.sink.apply_calls, [])
        self.assertEqual(engine.deliver_batch("event", dedupe_key=key)["applied"], 1)
        source_calls = list(self.source.calls)
        applied = list(self.sink.apply_calls)
        acked = self.row_record(key)
        self.assertEqual(engine.deliver_batch("event", dedupe_key=key)["considered"], 0)
        self.assertEqual(self.row_record(key), acked)
        self.assertEqual(self.source.calls, source_calls)
        self.assertEqual(self.sink.apply_calls, applied)

    def test_exact_offline_key_recovers_once_and_uncertain_key_stays_unselected(self):
        engine = self.engine()
        key = engine.accept(self.stage_event())["dedupe_key"]
        self.sink.available = False
        self.assertEqual(engine.deliver_batch("event", dedupe_key=key)["offline"], 1)
        self.sink.available = True
        self.sink.apply_mode = "uncertain"
        self.assertEqual(engine.deliver_batch("reconnect", dedupe_key=key)["uncertain"], 1)
        before = self.row_record(key)
        for trigger in ("event", "reconnect", "manual"):
            self.assertEqual(engine.deliver_batch(trigger, dedupe_key=key)["considered"], 0)
        self.assertEqual(self.row_record(key), before)
        self.assertEqual(len(self.sink.apply_calls), 1)


if __name__ == "__main__":
    unittest.main()
