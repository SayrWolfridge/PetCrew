from __future__ import annotations

import contextlib
import hashlib
import io
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest
import uuid
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))
import codex_parent_route as route


PARENT_WORKSPACE = "C:\\Projects\\PetCrew"
CHILD_WORKSPACE = "C:\\Projects\\ChildWorkspace"

THREADS_DDL = (
    "CREATE TABLE threads ("
    "id TEXT PRIMARY KEY, "
    "cwd TEXT NOT NULL, "
    "rollout_path TEXT NOT NULL DEFAULT '', "
    "thread_source TEXT, "
    "source TEXT, "
    "updated_at INTEGER NOT NULL, "
    "updated_at_ms INTEGER, "
    "archived INTEGER NOT NULL DEFAULT 0, "
    "agent_nickname TEXT)"
)


def edges_ddl(primary_key: bool) -> str:
    child_column = (
        "child_thread_id TEXT PRIMARY KEY" if primary_key else "child_thread_id TEXT"
    )
    return (
        "CREATE TABLE thread_spawn_edges ("
        "parent_thread_id TEXT NOT NULL, "
        f"{child_column}, "
        "status TEXT NOT NULL)"
    )


class CodexParentRouteTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.db = self.root / "state_5.sqlite"
        self.child = str(uuid.uuid4())
        self.parent = str(uuid.uuid4())
        self.child_session = "session:" + hashlib.sha256(
            self.child.encode("utf-8")).hexdigest()
        self.parent_session = "session:" + hashlib.sha256(
            self.parent.encode("utf-8")).hexdigest()

    def build(
        self,
        *,
        edge=True,
        edge_status="open",
        duplicate=False,
        primary_key=True,
        schema=True,
        edges_table=True,
        child_archived=0,
        parent_archived=0,
        child_kind=None,
        child_source=None,
        parent_kind=None,
        parent_source=None,
        missing_parent_row=False,
        self_edge=False,
    ):
        if self.db.exists():
            self.db.unlink()
        connection = sqlite3.connect(self.db)
        try:
            if schema:
                connection.execute(THREADS_DDL)
                if edges_table:
                    connection.execute(edges_ddl(primary_key))
                connection.execute(
                    "INSERT INTO threads "
                    "(id, cwd, updated_at, archived, thread_source, source) "
                    "VALUES (?, ?, ?, ?, ?, ?)",
                    (self.child, CHILD_WORKSPACE, 1, child_archived,
                     child_kind, child_source),
                )
                if not missing_parent_row:
                    connection.execute(
                        "INSERT INTO threads "
                        "(id, cwd, updated_at, archived, thread_source, source) "
                        "VALUES (?, ?, ?, ?, ?, ?)",
                        (self.parent, PARENT_WORKSPACE, 1, parent_archived,
                         parent_kind, parent_source),
                    )
                if edge and edges_table:
                    parent_id = self.child if self_edge else self.parent
                    connection.execute(
                        "INSERT INTO thread_spawn_edges "
                        "(parent_thread_id, child_thread_id, status) "
                        "VALUES (?, ?, ?)",
                        (parent_id, self.child, edge_status),
                    )
                    if duplicate:
                        connection.execute(
                            "INSERT INTO thread_spawn_edges "
                            "(parent_thread_id, child_thread_id, status) "
                            "VALUES (?, ?, ?)",
                            (parent_id, self.child, edge_status),
                        )
            connection.commit()
        finally:
            connection.close()

    def resolve(self, **overrides):
        arguments = dict(
            database_path=self.db,
            child_thread_id=self.child,
            expected_child_session=self.child_session,
            expected_parent_session=self.parent_session,
        )
        arguments.update(overrides)
        return route.resolve_native_parent(**arguments)

    def digest(self, raw_thread_id: str) -> str:
        return "session:" + hashlib.sha256(raw_thread_id.encode("utf-8")).hexdigest()

    def test_exact_positive_edge_and_digests_return_the_parent(self):
        self.build()
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            result = self.resolve()
        self.assertEqual(stdout.getvalue(), "")
        self.assertEqual(
            set(result),
            {"child_thread_id", "parent_thread_id", "workspace",
             "child_session", "parent_session"},
        )
        self.assertEqual(result["child_thread_id"], self.child)
        self.assertEqual(result["parent_thread_id"], self.parent)
        self.assertEqual(result["workspace"], PARENT_WORKSPACE)
        self.assertNotEqual(result["workspace"], CHILD_WORKSPACE)
        self.assertEqual(result["child_session"], self.child_session)
        self.assertEqual(result["parent_session"], self.parent_session)

    def test_wrong_parent_digest_rejects_the_route(self):
        self.build()
        wrong = "session:" + "c" * 64
        self.assertIsNone(self.resolve(expected_parent_session=wrong))

    def test_wrong_child_digest_rejects_the_route(self):
        self.build()
        wrong = self.digest(self.parent)
        self.assertIsNone(self.resolve(expected_child_session=wrong))

    def test_turn_key_parent_rejects_the_route(self):
        self.build()
        turn_key = "turn:" + hashlib.sha256(
            self.parent.encode("utf-8")).hexdigest()
        self.assertIsNone(self.resolve(expected_parent_session=turn_key))
        turn_key_upper = "turn:" + "A" * 64
        self.assertIsNone(self.resolve(expected_parent_session=turn_key_upper))

    def test_absent_edge_rejects_the_route(self):
        self.build(edge=False)
        self.assertIsNone(self.resolve())

    def test_duplicate_open_edge_rejects_the_route(self):
        self.build(duplicate=True, primary_key=False)
        self.assertIsNone(self.resolve())

    def test_closed_edge_rejects_the_route(self):
        self.build(edge_status="closed")
        self.assertIsNone(self.resolve())

    def test_archived_child_rejects_the_route(self):
        self.build(child_archived=1)
        self.assertIsNone(self.resolve())

    def test_archived_parent_rejects_the_route(self):
        self.build(parent_archived=1)
        self.assertIsNone(self.resolve())

    def test_self_edge_rejects_the_route(self):
        self.build(self_edge=True)
        self.assertIsNone(self.resolve())

    def test_guardian_child_rejects_the_route(self):
        self.build(child_kind="subagent",
                   child_source='{"subagent":{"other":"guardian"}}')
        self.assertIsNone(self.resolve())

    def test_guardian_parent_rejects_the_route(self):
        self.build(parent_kind="guardian_review",
                   parent_source='{"subagent":{"other":"guardian"}}')
        self.assertIsNone(self.resolve())

    def test_guardian_metadata_matches_hub_exactly_in_both_directions(self):
        # Real guardians: any thread_source in subagent/guardian_review plus
        # source JSON subagent.other == "guardian" (whitespace and extra keys
        # are still guardians).
        for kind, source in (
            ("subagent", ' { "subagent" : { "other" : "guardian" } } '),
            ("subagent", '{"subagent":{"other":"guardian","extra":"key"}}'),
            ("guardian_review", '{"subagent":{"other":"guardian"}}'),
        ):
            with self.subTest(kind=kind, source=source):
                self.build(child_kind=kind, child_source=source)
                self.assertIsNone(self.resolve())
        # Not guardians: malformed/partial metadata keeps the exact ordinary
        # route instead of guessing a classification.
        for kind, source in (
            ("subagent", "not json{"),
            ("subagent", '{"other":"guardian"}'),
            (None, '{"subagent":{"other":"guardian"}}'),
            ("subagent", None),
        ):
            with self.subTest(kind=kind, source=source):
                self.build(child_kind=kind, child_source=source)
                self.assertIsNotNone(self.resolve())

    def test_ordinary_user_child_metadata_stays_routable(self):
        for kind, source in (
            ("subagent", '{"subagent":{"other":"vscode"}}'),
            ("guardian_review", '{"subagent":{"other":"vscode"}}'),
            ("subagent", '{"other":"guardian"}'),
            ("subagent", "not json{"),
            (None, None),
            ("local_shell", None),
        ):
            with self.subTest(kind=kind, source=source):
                self.build(child_kind=kind, child_source=source)
                result = self.resolve()
                self.assertIsNotNone(result)
                self.assertEqual(result["parent_thread_id"], self.parent)

    def test_malformed_child_uuid_rejects_the_route(self):
        self.build()
        for value in (
            self.child.upper(),
            self.child.replace("-", ""),
            self.child[:35],
            "",
            None,
            7,
        ):
            with self.subTest(child_thread_id=value):
                self.assertIsNone(self.resolve(child_thread_id=value))

    def test_malformed_session_digest_rejects_the_route(self):
        self.build()
        for value in (
            "session:" + "A" * 64,
            "session:" + "a" * 63,
            "session:",
            "session:" + "a" * 65,
            self.digest(self.parent)[len("session:"):],
            "",
            None,
            7,
        ):
            with self.subTest(expected_parent_session=value):
                self.assertIsNone(self.resolve(expected_parent_session=value))

    def test_missing_schema_rejects_the_route(self):
        self.build(schema=False)
        self.assertIsNone(self.resolve())

    def test_missing_spawn_edge_table_rejects_the_route(self):
        self.build(edges_table=False)
        self.assertIsNone(self.resolve())

    def test_missing_parent_thread_row_rejects_the_route(self):
        self.build(missing_parent_row=True)
        self.assertIsNone(self.resolve())

    def test_nonexistent_database_stays_absent(self):
        missing = self.root / "absent.sqlite"
        self.assertIsNone(self.resolve(database_path=missing))
        self.assertFalse(missing.exists())
        self.assertIsNone(self.resolve(database_path=None))
        self.assertFalse(missing.exists())

    def test_input_database_bytes_and_directory_stay_unchanged(self):
        self.build()
        before = hashlib.sha256(self.db.read_bytes()).hexdigest()
        files_before = sorted(p.name for p in self.root.iterdir())
        self.assertIsNotNone(self.resolve())
        self.assertIsNone(self.resolve(expected_child_session="session:" + "a" * 64))
        self.assertIsNone(self.resolve(database_path=self.root / "absent.sqlite"))
        after = hashlib.sha256(self.db.read_bytes()).hexdigest()
        self.assertEqual(before, after)
        self.assertEqual(files_before, sorted(p.name for p in self.root.iterdir()))

    def test_resolver_uses_no_network_process_or_binding_calls(self):
        self.build()
        with mock.patch("socket.socket",
                        side_effect=AssertionError("no network")), \
             mock.patch("socket.create_connection",
                        side_effect=AssertionError("no network")), \
             mock.patch("subprocess.Popen",
                        side_effect=AssertionError("no process")), \
             mock.patch("subprocess.run",
                        side_effect=AssertionError("no process")), \
             mock.patch("subprocess.check_output",
                        side_effect=AssertionError("no process")):
            result = self.resolve()
        self.assertEqual(result["parent_thread_id"], self.parent)
        for forbidden in ("codex_relay", "return_journal", "opencode_bridge",
                          "codex_pickup", "desktop_queue"):
            self.assertNotIn(forbidden, vars(route))

    def test_wal_database_without_sidecars_stays_unchanged_and_skips_sqlite(self):
        self.build()
        connection = sqlite3.connect(self.db)
        try:
            self.assertEqual(connection.execute("PRAGMA journal_mode=WAL").fetchone(),
                             ("wal",))
        finally:
            connection.close()
        before = {p.name: p.read_bytes() for p in self.root.iterdir()}
        self.assertEqual(set(before), {self.db.name})
        with mock.patch.object(route.sqlite3, "connect") as connect:
            self.assertIsNone(self.resolve())
        connect.assert_not_called()
        self.assertEqual(before, {p.name: p.read_bytes() for p in self.root.iterdir()})

    def test_wal_database_with_sidecars_stays_unchanged_and_skips_sqlite(self):
        self.build()
        connection = sqlite3.connect(self.db)
        try:
            self.assertEqual(connection.execute("PRAGMA journal_mode=WAL").fetchone(),
                             ("wal",))
            connection.execute("UPDATE threads SET updated_at = 2")
            connection.commit()
            before = {p.name: p.read_bytes() for p in self.root.iterdir()}
            self.assertEqual(set(before),
                             {self.db.name, self.db.name + "-wal", self.db.name + "-shm"})
            with mock.patch.object(route.sqlite3, "connect") as connect:
                self.assertIsNone(self.resolve())
            connect.assert_not_called()
            self.assertEqual(before,
                             {p.name: p.read_bytes() for p in self.root.iterdir()})
        finally:
            connection.close()

    def test_invalid_header_stays_unchanged_and_skips_sqlite(self):
        for header in (b"invalid signature!!!", b"SQLite format 3\x00\x10\x00\x00\x01",
                       b"SQLite format 3\x00\x10\x00\x01\x00",
                       b"SQLite format 3\x00\x10\x00\x02\x01",
                       b"SQLite format 3\x00\x10\x00\x01\x02"):
            with self.subTest(header=header):
                self.db.write_bytes(header)
                before = {p.name: p.read_bytes() for p in self.root.iterdir()}
                with mock.patch.object(route.sqlite3, "connect") as connect:
                    self.assertIsNone(self.resolve())
                connect.assert_not_called()
                self.assertEqual(before,
                                 {p.name: p.read_bytes() for p in self.root.iterdir()})

    def test_truncated_header_stays_unchanged_and_skips_sqlite(self):
        header = b"SQLite format 3\x00\x10\x00\x01\x01"
        for length in (0, 15, 16, 18, 19):
            with self.subTest(length=length):
                self.db.write_bytes(header[:length])
                before = {p.name: p.read_bytes() for p in self.root.iterdir()}
                with mock.patch.object(route.sqlite3, "connect") as connect:
                    self.assertIsNone(self.resolve())
                connect.assert_not_called()
                self.assertEqual(before,
                                 {p.name: p.read_bytes() for p in self.root.iterdir()})

    def test_unreadable_header_stays_unchanged_and_skips_sqlite(self):
        self.build()
        before = {p.name: p.read_bytes() for p in self.root.iterdir()}
        with mock.patch.object(Path, "open", side_effect=PermissionError("fixture denied")), \
             mock.patch.object(route.sqlite3, "connect") as connect:
            self.assertIsNone(self.resolve())
        connect.assert_not_called()
        self.assertEqual(before, {p.name: p.read_bytes() for p in self.root.iterdir()})

    def test_header_read_is_bounded_and_rollback_database_remains_routable(self):
        self.build()
        with self.db.open("rb") as database:
            with mock.patch.object(Path, "open") as open_file:
                reader = open_file.return_value.__enter__.return_value
                reader.read.side_effect = database.read
                result = self.resolve()
        open_file.assert_called_once_with("rb")
        reader.read.assert_called_once_with(20)
        self.assertEqual(result["parent_thread_id"], self.parent)


if __name__ == "__main__":
    unittest.main()
