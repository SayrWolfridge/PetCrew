from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).parents[1] / "scripts"


def load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


bridge = load("approval_test_bridge", SCRIPT / "petcrew_bridge.py")
status = load("approval_test_status", SCRIPT / "codex_approval_status.py")


class Fixture(unittest.TestCase):
    raw_session = "22222222-2222-4222-8222-222222222222"
    raw_turn = "33333333-3333-4333-8333-333333333333"
    caller_turn = "44444444-4444-4444-8444-444444444444"

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "data"
        self.home = Path(self.temp.name) / "codex"
        self.root.mkdir()
        self.home.mkdir()
        self._create_db()
        self.event = bridge.make_event(
            status._opaque(self.raw_session, "session:"),
            status._opaque(self.raw_turn, "turn:"),
            "agent.attention_requested",
            {
                "phase": "waiting_approval",
                "current_action": "Ждёт подтверждения",
                "task": {"title": "Задача Codex", "detail": None},
                "project": None,
                "attention": {"kind": "approval", "summary": "Ждёт подтверждения", "requested_at": "2026-10-12T00:00:00Z"},
            },
        )
        self.assertTrue(bridge.persist_registry_event(self.event, self.root))
        self.watch = {
            "version": status.VERSION,
            "session_id": self.event["session_id"],
            "agent_id": self.event["agent_id"],
            "request_event_id": self.event["event_id"],
            "sequence": self.event["sequence"],
            "template": self.event,
            "_path": self._watch_path(),
        }
        status._watch_dir(self.root).mkdir(exist_ok=True)
        self._write_watch(self.watch)
        self.posted = []

    def _create_db(self, *, child: str | None = None, ambiguous: bool = False):
        for existing in self.home.glob("*.sqlite"):
            existing.unlink()
        state = sqlite3.connect(self.home / "state_5.sqlite")
        state.execute("CREATE TABLE threads(id TEXT, updated_at INTEGER)")
        state.execute("CREATE TABLE thread_spawn_edges(parent_thread_id TEXT, child_thread_id TEXT, status TEXT)")
        state.execute("INSERT INTO threads VALUES (?, 20)", (self.raw_session,))
        turn_thread = child or self.raw_session
        if child:
            state.execute("INSERT INTO threads VALUES (?, 19)", (child,))
            state.execute("INSERT INTO thread_spawn_edges VALUES (?, ?, 'closed')", (self.raw_session, child))
            if ambiguous:
                state.execute("INSERT INTO threads VALUES (?, 18)", ("55555555-5555-4555-8555-555555555555",))
                state.execute("INSERT INTO thread_spawn_edges VALUES (?, ?, 'closed')", ("55555555-5555-4555-8555-555555555555", child))
        state.commit()
        state.close()
        history = sqlite3.connect(self.home / "thread_history_1.sqlite")
        history.execute("CREATE TABLE thread_turns(thread_id TEXT, turn_id TEXT, started_at INTEGER, status TEXT)")
        if child:
            history.execute("INSERT INTO thread_turns VALUES (?, ?, 20, 'inProgress')", (self.raw_session, self.caller_turn))
        history.execute("INSERT INTO thread_turns VALUES (?, ?, 19, 'inProgress')", (turn_thread, self.raw_turn))
        history.commit()
        history.close()

    def _watch_path(self):
        return status._watch_dir(self.root) / f"{status._watch_key(self.event['session_id'], self.event['agent_id'])}.json"

    def _write_watch(self, watch):
        clean = {key: value for key, value in watch.items() if not key.startswith("_")}
        watch["_path"].write_text(json.dumps(clean), encoding="utf-8")

    def snapshot(self, flags, *, session=None, turn=None, active=True, turn_status="inProgress"):
        return {
            "schemaVersion": 1,
            "polls": [{
                "thread": {"id": session or self.raw_session, "status": {"type": "active" if active else "idle", "activeFlags": flags}},
                "latestTurn": {"id": turn or self.raw_turn, "status": turn_status},
            }],
        }

    def apply(self, flags, **kwargs):
        return status.apply_snapshot(self.root, self.watch, self.raw_session, self.raw_turn, self.snapshot(flags, **kwargs), bridge_module=bridge)

    def current(self):
        return status._current_event(self.root, self.watch)

    def test_permission_request_persists_opaque_generation_only(self):
        raw_payload = {"session_id": self.raw_session, "turn_id": self.raw_turn, "tool_name": "private-tool", "tool_input": {"secret": "private-input"}, "reason": "private-reason", "environment": {"PRIVATE_ENV": "secret"}}
        with patch.object(status, "_client_admission", return_value=(Path("node"), Path("server"))), patch.object(status, "_spawn_observer", return_value=True):
            self.assertTrue(status.register_permission_watch(raw_payload, self.event, data_dir=self.root))
        encoded = self._watch_path().read_bytes()
        self.assertLess(len(encoded), status.MAX_WATCH_BYTES)
        for secret in (self.raw_session, self.raw_turn, "private-input", "private-reason", "private-tool", "PRIVATE_ENV"):
            self.assertNotIn(secret.encode(), encoded)
        value = json.loads(encoded)
        self.assertEqual(value["request_event_id"], self.event["event_id"])
        self.assertEqual(value["sequence"], self.event["sequence"])
        self.assertEqual(value["session_id"], self.event["session_id"])
        self.assertEqual(value["agent_id"], self.event["agent_id"])

    def test_registration_without_official_admission_preserves_existing_state(self):
        with patch.object(status, "_client_admission", return_value=None):
            self.assertFalse(status.register_permission_watch({"session_id": self.raw_session, "turn_id": self.raw_turn}, self.event, data_dir=self.root))
        self.assertEqual(self.current(), self.event)

    def test_approval_remains_then_empty_flags_clears_and_duplicate_is_idempotent(self):
        posted = []
        with patch.object(bridge, "post_event", side_effect=lambda event, data_dir=None: posted.append(event) or True):
            self.assertEqual(self.apply(["waitingOnApproval"]), "unchanged")
            self.assertEqual(self.apply(["waitingOnApproval", "waitingOnUserInput"]), "unchanged")
            self.assertEqual(self.apply([]), "updated")
            self.assertEqual(self.current()["payload"]["phase"], "working")
            self.assertNotIn("attention", self.current()["payload"])
            self.assertEqual(self.apply([]), "unchanged")
        self.assertEqual(len(posted), 1)

    def test_another_pending_request_restores_approval_attention(self):
        self.apply([])
        self.assertEqual(self.apply(["waitingOnApproval"]), "updated")
        self.assertEqual(self.current()["payload"]["phase"], "waiting_approval")
        self.assertEqual(self.current()["payload"]["attention"]["kind"], "approval")

    def test_input_wait_projects_with_approval_priority(self):
        self.assertEqual(self.apply(["waitingOnUserInput"]), "updated")
        self.assertEqual(self.current()["payload"]["phase"], "waiting_input")
        self.assertEqual(self.current()["payload"]["attention"]["kind"], "input")

    def test_unknown_missing_flags_and_unknown_status_preserve(self):
        for snap in (self.snapshot(["futureFlag"]), {"schemaVersion": 1, "polls": [{"thread": {"id": self.raw_session, "status": {"type": "active"}}, "latestTurn": {"id": self.raw_turn, "status": "inProgress"}}]}, self.snapshot([], turn_status="future")):
            before = self.current()
            self.assertEqual(status.apply_snapshot(self.root, self.watch, self.raw_session, self.raw_turn, snap, bridge_module=bridge), "preserved")
            self.assertEqual(self.current(), before)

    def test_initial_empty_flags_keeps_watch_for_later_approval(self):
        self.assertEqual(self.apply([]), "updated")
        self.assertTrue(self._watch_path().exists())
        self.assertEqual(self.apply(["waitingOnApproval"]), "updated")
        self.assertEqual(self.current()["payload"]["phase"], "waiting_approval")

    def test_terminal_snapshot_retires_watch_without_completion_write(self):
        before = self.current()
        self.assertEqual(self.apply([], active=False), "retired")
        self.assertFalse(self._watch_path().exists())
        self.assertEqual(self.current(), before)

    def test_mismatched_turn_does_not_project(self):
        self.assertEqual(self.apply([], turn="66666666-6666-4666-8666-666666666666"), "preserved")
        self.assertEqual(self.current(), self.event)

    def test_official_wait_threads_wire_shape_is_reduced_to_internal_lifecycle_schema(self):
        wire = {
            "polls": [{
                "thread": {"id": self.raw_session, "status": {"type": "active", "activeFlags": [], "title": "discard me"}, "extra": "discard me"},
                "latestTurn": {"id": self.raw_turn, "status": "inProgress", "items": [{"text": "private output"}]},
                "extra": "discard me",
            }],
            "timedOut": False,
            "wake": {"kind": "snapshot", "privateCursor": "discard me"},
        }
        result = {"isError": False, "content": [{"type": "text", "text": json.dumps(wire)}]}
        self.assertEqual(status._snapshot_content(result), self.snapshot([]))
        self.assertNotIn("private output", json.dumps(status._snapshot_content(result)))
        for malformed in (
            {"schemaVersion": 2, "polls": wire["polls"]},
            {"polls": wire["polls"], "timedOut": "false", "wake": None},
            {"polls": wire["polls"], "timedOut": False, "wake": None, "futureField": True},
        ):
            with self.subTest(malformed=list(malformed)):
                self.assertIsNone(status._snapshot_content({"isError": False, "content": [{"type": "text", "text": json.dumps(malformed)}]}))

    def test_missing_or_duplicate_exact_native_identity_preserves_waiting_card(self):
        missing = {"schemaVersion": 1, "polls": [{"thread": {"id": self.raw_session, "status": {"type": "active", "activeFlags": []}}, "latestTurn": {"id": "other-turn", "status": "inProgress"}}]}
        duplicate = self.snapshot([])
        duplicate["polls"].append(json.loads(json.dumps(duplicate["polls"][0])))
        for snapshot in (missing, duplicate):
            with self.subTest(count=len(snapshot["polls"])):
                self.assertEqual(status.apply_snapshot(self.root, self.watch, self.raw_session, self.raw_turn, snapshot, bridge_module=bridge), "preserved")
                self.assertEqual(self.current(), self.event)

    def test_later_registry_generation_wins_and_stale_watch_cannot_write(self):
        baseline = self.current()
        later = bridge.make_event(self.event["session_id"], self.event["agent_id"], "agent.activity", {**self.event["payload"], "phase": "working"})
        self.assertTrue(bridge.persist_registry_event(later, self.root))
        self.assertEqual(status.apply_snapshot(self.root, self.watch, self.raw_session, self.raw_turn, self.snapshot(["waitingOnApproval"]), baseline_event=baseline, bridge_module=bridge), "preserved")
        self.assertEqual(self.current(), later)
        # A new request replaces the watch generation, so its old snapshot is ignored.
        newer = dict(self.watch, request_event_id="new-event", sequence=self.watch["sequence"] + 1)
        self._write_watch(newer)
        before = self.current()
        self.assertEqual(self.apply(["waitingOnApproval"]), "preserved")
        self.assertEqual(self.current(), before)

    def test_snapshot_baseline_is_captured_before_provider_and_rechecked_before_cas(self):
        later = bridge.make_event(self.event["session_id"], self.event["agent_id"], "agent.activity", {**self.event["payload"], "phase": "working", "current_action": "Свежая активность"})
        def source(*_args, **_kwargs):
            bridge.persist_registry_event(later, self.root)
            return self.snapshot([])
        with patch.object(status, "_call_read_thread", side_effect=source):
            self.assertEqual(status._observe_cycle(self.root, object(), home=self.home, bridge_module=bridge), 0)
        self.assertEqual(self.current(), later)

    def test_terminal_turn_status_retires_without_provider_call(self):
        history = sqlite3.connect(self.home / "thread_history_1.sqlite")
        history.execute("UPDATE thread_turns SET status='completed' WHERE turn_id=?", (self.raw_turn,))
        history.commit()
        history.close()
        with patch.object(status, "_call_read_thread", side_effect=AssertionError("provider must not be called")):
            self.assertEqual(status._observe_cycle(self.root, object(), home=self.home, bridge_module=bridge), 0)
        self.assertFalse(self._watch_path().exists())
        self.assertEqual(self.current(), self.event)

    def test_child_wait_uses_compact_wait_threads_and_exact_child_identity(self):
        child = "77777777-7777-4777-8777-777777777777"
        self._create_db(child=child)
        snap = {"schemaVersion": 1, "polls": [{"thread": {"id": child, "status": {"type": "active", "activeFlags": []}}, "latestTurn": {"id": self.raw_turn, "status": "inProgress"}}]}
        called = {}
        with patch.object(status, "_call_wait_threads", side_effect=lambda client, targets, caller, caller_turn: called.update(targets=targets, caller=caller, caller_turn=caller_turn) or snap):
            self.assertEqual(status._observe_cycle(self.root, object(), home=self.home, bridge_module=bridge), 1)
        self.assertEqual(called, {"targets": [{"threadId": child}], "caller": self.raw_session, "caller_turn": self.caller_turn})
        self.assertEqual(self.current()["payload"]["phase"], "working")

    def _add_second_direct_watch(self):
        raw_session = "99999999-9999-4999-8999-999999999999"
        raw_turn = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        event = bridge.make_event(
            status._opaque(raw_session, "session:"), status._opaque(raw_turn, "turn:"),
            "agent.attention_requested", {**self.event["payload"]},
        )
        self.assertTrue(bridge.persist_registry_event(event, self.root))
        path = status._watch_dir(self.root) / f"{status._watch_key(event['session_id'], event['agent_id'])}.json"
        watch = {"version": status.VERSION, "session_id": event["session_id"], "agent_id": event["agent_id"], "request_event_id": event["event_id"], "sequence": event["sequence"], "template": event, "_path": path}
        clean = {key: value for key, value in watch.items() if not key.startswith("_")}
        path.write_text(json.dumps(clean), encoding="utf-8")
        return raw_session, raw_turn, event, watch

    def test_one_group_timeout_does_not_suppress_later_independent_group(self):
        second_session, second_turn, second_event, _ = self._add_second_direct_watch()
        watches = status._read_watches(self.root)
        identities = {
            self.event["session_id"]: (self.raw_session, self.raw_session, self.raw_turn, self.caller_turn, "inProgress", "inProgress"),
            second_event["session_id"]: (second_session, second_session, second_turn, "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb", "inProgress", "inProgress"),
        }
        ordered_sessions = [watch["session_id"] for watch in watches]
        failed_session_id, succeeded_session_id = ordered_sessions
        failed_raw = identities[failed_session_id][0]
        succeeded_raw = identities[succeeded_session_id][0]
        succeeded_turn = identities[succeeded_session_id][2]
        successful = {"schemaVersion": 1, "polls": [{"thread": {"id": succeeded_raw, "status": {"type": "active", "activeFlags": []}}, "latestTurn": {"id": succeeded_turn, "status": "inProgress"}}]}
        def provider(_client, target_session, *_args):
            return None if target_session == failed_raw else successful
        with patch.object(status, "_resolve_identity", side_effect=lambda watch, _home: identities[watch["session_id"]]), patch.object(status, "_call_read_thread", side_effect=provider):
            self.assertEqual(status._observe_cycle(self.root, object(), home=self.home, bridge_module=bridge), 1)
        self.assertEqual(self.current()["payload"]["phase"], "waiting_approval" if self.event["session_id"] == failed_session_id else "working")
        second_current = status._current_event(self.root, {"template": second_event})
        self.assertEqual(second_current["payload"]["phase"], "waiting_approval" if second_event["session_id"] == failed_session_id else "working")

    def test_all_group_timeouts_end_cycle_and_retain_every_waiting_card(self):
        _, _, second_event, _ = self._add_second_direct_watch()
        before_first = self.current()
        before_second = second_event
        identities = {
            self.event["session_id"]: (self.raw_session, self.raw_session, self.raw_turn, self.caller_turn, "inProgress", "inProgress"),
            second_event["session_id"]: ("99999999-9999-4999-8999-999999999999", "99999999-9999-4999-8999-999999999999", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb", "inProgress", "inProgress"),
        }
        with patch.object(status, "_resolve_identity", side_effect=lambda watch, _home: identities[watch["session_id"]]), patch.object(status, "_call_read_thread", return_value=None):
            self.assertIsNone(status._observe_cycle(self.root, object(), home=self.home, bridge_module=bridge))
        self.assertEqual(self.current(), before_first)
        second_current = status._current_event(self.root, {"template": second_event})
        self.assertEqual(second_current, before_second)

    def test_child_owner_requires_unique_proven_closed_edge_chain(self):
        child = "77777777-7777-4777-8777-777777777777"
        self._create_db(child=child)
        resolved = status._resolve_identity(self.watch, self.home)
        self.assertEqual(resolved, (self.raw_session, child, self.raw_turn, self.caller_turn, "inProgress", "inProgress"))
        self.assertTrue(status._has_ancestry(self.home, child, self.raw_session))

    def test_ambiguous_foreign_and_missing_ancestry_preserve_identity(self):
        child = "77777777-7777-4777-8777-777777777777"
        for setup in ("ambiguous", "foreign"):
            with self.subTest(setup=setup):
                self._create_db(child=child, ambiguous=setup == "ambiguous")
                if setup == "foreign":
                    db = sqlite3.connect(self.home / "state_5.sqlite")
                    db.execute("DELETE FROM thread_spawn_edges")
                    db.commit()
                    db.close()
                self.assertIsNone(status._resolve_identity(self.watch, self.home))
                for path in self.home.glob("*.sqlite"):
                    path.unlink()
        self._create_db(child=child)
        history = sqlite3.connect(self.home / "thread_history_1.sqlite")
        history.execute("INSERT INTO thread_turns VALUES (?, ?, 18, 'inProgress')", ("88888888-8888-4888-8888-888888888888", self.raw_turn))
        history.commit()
        history.close()
        self.assertIsNone(status._resolve_identity(self.watch, self.home))

    def test_observation_cycle_reacquires_latest_flags_after_restart(self):
        # Exercise a fresh cycle with a restart-like client and no stored cursor.
        class CycleClient:
            def __init__(self, snap): self.snap = snap; self.calls = []
        snap = self.snapshot([])
        client = CycleClient(snap)
        with patch.object(status, "_call_read_thread", return_value=snap):
            self.assertEqual(status._observe_cycle(self.root, client, home=self.home, bridge_module=bridge), 1)
        self.assertEqual(self.current()["payload"]["phase"], "working")

    def test_transport_arguments_use_exact_caller_turn_and_local_default(self):
        captured = {}
        class Client:
            def request(self, method, params):
                captured["method"] = method
                captured["params"] = params
                return None
        self.assertIsNone(status._call_read_thread(Client(), self.raw_session, self.raw_turn, self.raw_session, self.caller_turn))
        params = captured["params"]
        self.assertEqual(params["arguments"], {"threadId": self.raw_session, "turnLimit": 1, "includeOutputs": False, "maxOutputCharsPerItem": 0})
        self.assertEqual(params["_meta"], {"codex_thread_id": self.raw_session, "codex_turn_id": self.caller_turn})
        self.assertNotIn("hostId", params["arguments"])
        self.assertIsNone(status._call_wait_threads(Client(), [{"threadId": "77777777-7777-4777-8777-777777777777"}], self.raw_session, self.caller_turn))
        self.assertNotIn("hostId", captured["params"]["arguments"]["targets"][0])

    def test_self_read_thread_extracts_only_exact_lifecycle_metadata(self):
        captured = {}
        payload = {
            "schemaVersion": 1,
            "thread": {"id": self.raw_session, "status": {"type": "active", "activeFlags": []}, "title": "sensitive title"},
            "turns": [{"id": self.raw_turn, "status": "inProgress", "items": [{"text": "sensitive output"}]}],
            "page": {"cursor": "opaque-cursor", "large": "discard"},
        }
        class Client:
            def request(self, method, params):
                captured["params"] = params
                return {"result": {"isError": False, "content": [{"type": "text", "text": json.dumps(payload)}]}}
        snapshot = status._call_read_thread(Client(), self.raw_session, self.raw_turn, self.raw_session, self.caller_turn)
        self.assertEqual(snapshot, {"schemaVersion": 1, "polls": [{"thread": {"id": self.raw_session, "status": {"type": "active", "activeFlags": []}}, "latestTurn": {"id": self.raw_turn, "status": "inProgress"}}]})
        self.assertEqual(captured["params"]["_meta"], {"codex_thread_id": self.raw_session, "codex_turn_id": self.caller_turn})
        self.assertNotIn("sensitive title", json.dumps(snapshot))
        self.assertNotIn("sensitive output", json.dumps(snapshot))

    def test_watch_generation_lock_fails_soft_without_replacing_request(self):
        before = self._watch_path().read_bytes()
        payload = {"session_id": self.raw_session, "turn_id": self.raw_turn}
        with status._watch_guard(self._watch_path()) as locked:
            self.assertTrue(locked)
            with patch.object(status, "_client_admission", return_value=(Path("node"), Path("server"))), patch.object(status, "_spawn_observer", return_value=True):
                self.assertFalse(status.register_permission_watch(payload, self.event, data_dir=self.root))
        self.assertEqual(self._watch_path().read_bytes(), before)

    def test_watch_batch_is_capped_and_round_robin_reaches_later_records(self):
        directory = status._watch_dir(self.root)
        for index in range(69):
            path = directory / f"{index:064x}.json"
            path.write_text(json.dumps({
                "version": status.VERSION,
                "session_id": "session:" + f"{index:064x}",
                "agent_id": "turn:" + f"{index:064x}",
                "request_event_id": f"generation-{index}",
                "sequence": index,
                "template": {},
            }), encoding="utf-8")
        first = status._read_watches(self.root)
        second = status._read_watches(self.root)
        self.assertEqual(len(first), 64)
        self.assertEqual(len(second), 64)
        self.assertGreater(len({watch["_path"].name for watch in first + second}), 64)

    def test_retirement_cannot_delete_a_replacement_generation(self):
        newer = dict(self.watch, request_event_id="new-generation", sequence=self.watch["sequence"] + 1)
        self._write_watch(newer)
        self.assertFalse(status._retire(self._watch_path(), self.watch))
        stored = json.loads(self._watch_path().read_text(encoding="utf-8"))
        self.assertEqual(stored["request_event_id"], "new-generation")

    def test_source_failure_ends_observer_and_terminates_only_its_node_child(self):
        class Child:
            def __init__(self):
                self.stdin = type("Input", (), {"close": lambda *_: None})()
                self.terminated = False
                self.killed = False
            def poll(self): return None
            def terminate(self): self.terminated = True
            def wait(self, timeout=None): return 0
            def kill(self): self.killed = True
        child = Child()
        with patch.object(status, "_client_admission", return_value=(Path("node"), Path("server"))), \
                patch.object(status, "_launch_mcp", return_value=(child, object())), \
                patch.object(status, "_initialize", return_value=True), \
                patch.object(status, "_observe_cycle", return_value=None):
            self.assertEqual(status.observe(self.root, max_cycles=3, sleep=lambda _: None), 0)
        self.assertTrue(child.terminated)
        self.assertFalse(child.killed)

    def test_singleton_lock_has_one_winner(self):
        path = status._watch_dir(self.root) / ".observer.lock"
        first, second = status.SingletonLock(path), status.SingletonLock(path)
        self.assertTrue(first.acquire())
        try:
            self.assertFalse(second.acquire())
        finally:
            first.release()
        self.assertTrue(second.acquire())
        second.release()

    def test_mcp_frame_over_limit_and_timeout_fail_soft(self):
        class Stream:
            def __init__(self, value): self.value = value
            def readline(self, limit): return self.value[:limit]
        class Process:
            def __init__(self, line): self.stdout = Stream(line); self.stdin = type("Sink", (), {"write": lambda *_: None, "flush": lambda *_: None})()
        over = status.MCPStdio(Process(b"x" * (status.MAX_RESPONSE_BYTES + 1) + b"\n"))
        self.assertIsNone(over.request("tools/list", timeout=0.01))
        timeout = status.MCPStdio(Process(b""))
        self.assertIsNone(timeout.request("tools/list", timeout=0.01))

    def test_source_error_or_disconnect_leaves_registry_untouched(self):
        before = self.current()
        with patch.object(status, "_call_read_thread", return_value=None):
            self.assertIsNone(status._observe_cycle(self.root, object(), home=self.home, bridge_module=bridge))
        self.assertEqual(self.current(), before)


if __name__ == "__main__":
    unittest.main()
