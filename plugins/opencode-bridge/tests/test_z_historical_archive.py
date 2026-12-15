from __future__ import annotations

import copy
import json
import threading
import unittest
from datetime import datetime, timedelta, timezone
from unittest import mock

import test_source_pickup as fixtures
import test_relay_metadata_routes as routes
import return_journal as jm
import opencode_bridge as bridge
import codex_reader_server as reader
from source_pickup import SourcePickup

EVIDENCE = "a" * 64
SOURCE, OTHER_SOURCE = fixtures.SOURCE, fixtures.OTHER_SOURCE


class HistoricalArchiveTests(unittest.TestCase):
    setUp = fixtures.SourcePickupTests.setUp
    tearDown = fixtures.SourcePickupTests.tearDown
    _record = fixtures.SourcePickupTests._record
    _notice = fixtures.SourcePickupTests._notice
    _bytes = fixtures.SourcePickupTests._bytes

    def batch(self, count=5):
        records = [self._record(i) for i in range(count)]
        for i, record in enumerate(records):
            record.created_at = (datetime.now(timezone.utc) - timedelta(days=3)).isoformat()
            record.terminal_phase = "completed" if i == 0 else "failed"
            record.error_class = "historical_fixture" if i else ""
        with self.journal._lock:
            self.journal._get_journal(records[0].source_key)._persist()
        plan = self._notice()
        listed = self.pickup.list_returns(SOURCE)
        closed = self.pickup.resolve_notice(SOURCE, plan["notice_id"], listed["resolution_token"])
        self.assertTrue(closed["resolved"])
        items = [{"provider": r.provider, "completion_id": r.completion_id,
                  "binding_generation": r.binding_generation, "job_id": r.job_id,
                  "reason": "historical_empty" if i == 0 else "historical_failed"}
                 for i, r in enumerate(records)]
        return records, items

    def prepare(self, items):
        return self.pickup.prepare_archive(SOURCE, items, EVIDENCE)["archive_token"]

    def commit(self, items, token):
        return self.pickup.archive_returns(SOURCE, items, EVIDENCE, token)

    def test_five_to_zero_reload_replay_preserves_outcomes_and_retention(self):
        records, items = self.batch()
        canonical = [r.to_dict() for r in records]
        calls = self.providers.calls
        before = self._bytes()
        token = self.prepare(items)
        self.assertEqual(before, self._bytes())
        self.assertEqual(self.providers.calls, calls)
        self.assertEqual(self.commit(items, token)["count"], 5)
        self.assertEqual([r.to_dict() for r in records], canonical)
        self.assertEqual(self.pickup.list_returns(SOURCE)["returns"], [])
        history = self.pickup.list_archived(SOURCE)["archived"]
        self.assertEqual(len(history), 5)
        self.assertEqual(sorted(r["phase"] for r in history), ["completed"] + ["failed"] * 4)
        self.assertNotIn("token_sha256", json.dumps(history))
        after = self._bytes()
        self.assertTrue(self.commit(items, token)["duplicate"])
        self.assertEqual(after, self._bytes())
        with self.assertRaisesRegex(RuntimeError, "archive_replay_mismatch"):
            self.commit(items[:1], token)
        self.assertEqual(after, self._bytes())
        reloaded = jm.ReturnJournal()
        fresh = SourcePickup("test-install-secret", journal=reloaded, providers=self.providers)
        self.assertEqual(fresh.list_archived(SOURCE)["archived"], history)
        self.assertTrue(fresh.archive_returns(SOURCE, items, EVIDENCE, token)["duplicate"])
        journal = reloaded._get_journal(records[0].source_key)
        self.assertTrue({r.job_id for r in records}.issubset(journal._wake_pending_jobs()))
        for item in items:
            replay = reloaded.update_source_wake(SOURCE, "intake_receipt", {k: item[k] for k in item if k != "reason"})
            self.assertTrue(replay["duplicate"])
        self.assertEqual(fresh.list_returns(SOURCE)["returns"], [])

    def test_new_receipt_invalidates_preview_then_remains_pending(self):
        records, items = self.batch()
        token = self.prepare(items)
        new = self._record(99)
        before = self._bytes()
        with self.assertRaisesRegex(RuntimeError, "stale_archive_token"):
            self.commit(items, token)
        self.assertEqual(before, self._bytes())
        self.commit(items, self.prepare(items))
        self.assertEqual([r["job_id"] for r in self.pickup.list_returns(SOURCE)["returns"]], [new.job_id])

    def test_canonical_change_stales_token_and_failures_are_atomic(self):
        records, items = self.batch()
        token = self.prepare(items)
        records[1].error_class = "changed"
        before = self._bytes()
        with self.assertRaisesRegex(RuntimeError, "stale_archive_token"):
            self.commit(items, token)
        self.assertEqual(before, self._bytes())
        token = self.prepare(items)
        snapshot = self.journal.source_wake_snapshot(SOURCE)
        with mock.patch.object(jm, "_atomic_json_write", side_effect=OSError("disk full")):
            with self.assertRaises(OSError):
                self.commit(items, token)
        self.assertEqual(self.journal.source_wake_snapshot(SOURCE), snapshot)
        self.assertEqual(before, self._bytes())

    def test_active_accepted_recent_foreign_and_wrong_phase_rejected(self):
        records, items = self.batch()
        for field, value in (("lifecycle", "waiting"), ("claimed", False),
                             ("bookkeeping_closed", False), ("terminal_phase", "failed"),
                             ("terminal_evidence", "source_pickup_accepted"),
                             ("created_at", datetime.now(timezone.utc).isoformat())):
            old = getattr(records[0], field)
            setattr(records[0], field, value)
            before = self._bytes()
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                self.prepare(items)
            self.assertEqual(before, self._bytes())
            setattr(records[0], field, old)
        foreign = copy.deepcopy(items)
        foreign[1]["binding_generation"] = "foreign"
        with self.assertRaisesRegex(RuntimeError, "archive_identity_missing"):
            self.prepare(foreign)
        with self.assertRaisesRegex(RuntimeError, "source_wake_absent"):
            self.pickup.prepare_archive(OTHER_SOURCE, items, EVIDENCE)
        token = self.prepare(items)
        self.commit(items, token)
        with self.assertRaisesRegex(RuntimeError, "archive_replay_mismatch"):
            self.commit(items, "0" * 64)

    def test_open_notice_and_malformed_batch_leave_bytes_unchanged(self):
        _, items = self.batch()
        for bad in ([], [items[0]] * 2, [{**items[0], "provider": []}],
                    [{**items[0], "reason": []}], [{**items[0], "unexpected": True}],
                    [{**items[0], "job_id": "bad|identity"}]):
            before = self._bytes()
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                self.prepare(bad)
            self.assertEqual(before, self._bytes())
        self.pickup.open_manual_pickup(SOURCE)
        with self.assertRaisesRegex(RuntimeError, "archive_notice_open"):
            self.prepare(items)


class ArchiveMcpTests(unittest.TestCase):
    def test_three_tools_schema_and_exact_dispatch(self):
        item = {"provider": "opencode", "completion_id": "completion:" + "1" * 64,
                "binding_generation": "gen", "job_id": "job", "reason": "historical_empty"}
        common = {"source_thread_id": SOURCE, "items": [item], "evidence_sha256": EVIDENCE}
        cases = [("relay_prepare_archive", common, "prepare"),
                 ("relay_archive_returns", {**common, "archive_token": "b" * 64}, "commit"),
                 ("relay_list_archived", {"source_thread_id": SOURCE}, "list")]
        schemas = {t["name"]: t["inputSchema"] for t in bridge.TOOLS}
        with mock.patch.object(bridge, "EXTERNAL_SERVER_MODE", True), \
             mock.patch.object(bridge, "_validate_workspace", side_effect=AssertionError("workspace")), \
             mock.patch.object(bridge, "_codex_reader_request", return_value={"ok": True}) as request:
            for name, args, suffix in cases:
                self.assertFalse(schemas[name]["additionalProperties"])
                self.assertEqual(set(schemas[name]["required"]), set(args))
                self.assertTrue(bridge.call_tool(name, args)["structuredContent"]["ok"])
                self.assertEqual(request.call_args.args[:2], ("/v1/relay/archive/" + suffix, args))
            for bad in ({**common, "extra": True}, {**common, "evidence_sha256": "bad"},
                        {**common, "items": [{**item, "reason": []}]}):
                with self.assertRaises(ValueError): bridge.call_tool("relay_prepare_archive", bad)
        with mock.patch.object(bridge, "EXTERNAL_SERVER_MODE", False):
            with self.assertRaises(RuntimeError): bridge.call_tool("relay_prepare_archive", common)


class ArchiveHttpTests(unittest.TestCase):
    setUp = fixtures.SourcePickupTests.setUp
    tearDown = fixtures.SourcePickupTests.tearDown
    _record = fixtures.SourcePickupTests._record
    _notice = fixtures.SourcePickupTests._notice
    batch = HistoricalArchiveTests.batch
    _post = routes.RelayMetadataRouteTests._post

    def test_http_authenticated_exact_prepare_commit_history(self):
        _, items = self.batch()
        self.password = "test-install-secret"
        server = reader.create_codex_reader_server(self.password, port=0, source_pickup=self.pickup)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.base = f"http://127.0.0.1:{server.server_port}"
        body = {"source_thread_id": SOURCE, "items": items, "evidence_sha256": EVIDENCE}
        try:
            for route in ("prepare", "commit", "list"):
                self.assertEqual(self._post("/v1/relay/archive/" + route, body, auth=False)[0], 401)
            self.assertEqual(self._post("/v1/relay/archive/prepare", {**body, "extra": 1})[0], 400)
            raw = json.dumps(body).replace('"source_thread_id":', '"source_thread_id":"' + SOURCE + '","source_thread_id":')
            self.assertEqual(self._post("/v1/relay/archive/prepare", {}, raw=raw.encode())[0], 400)
            status, result = self._post("/v1/relay/archive/prepare", body)
            self.assertEqual(status, 200)
            token = result["result"]["archive_token"]
            self.assertEqual(self._post("/v1/relay/archive/commit", {**body, "archive_token": "0" * 64})[0], 409)
            def request(path, payload):
                status, response = self._post(path, payload)
                if status != 200:
                    raise RuntimeError(response["error"])
                return response["result"]
            with mock.patch.object(bridge, "EXTERNAL_SERVER_MODE", True), \
                 mock.patch.object(bridge, "_codex_reader_request", side_effect=request):
                def rpc(name, args):
                    response = bridge.handle_rpc({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                                  "params": {"name": name, "arguments": args}})
                    self.assertNotIn("error", response)
                    self.assertFalse(response["result"].get("isError", False), response)
                    return response["result"]["structuredContent"]
                preview = rpc("relay_prepare_archive", body)
                self.assertEqual(preview["archive_token"], token)
                result = rpc("relay_archive_returns", {**body, "archive_token": token})
                self.assertEqual(result["count"], 5)
                result = rpc("relay_list_archived", {"source_thread_id": SOURCE})
                self.assertEqual(len(result["archived"]), 5)
            self.assertEqual(self.pickup.list_returns(SOURCE)["returns"], [])
        finally:
            server.shutdown()
            server.server_close()
            thread.join(2)


if __name__ == "__main__":
    unittest.main()
