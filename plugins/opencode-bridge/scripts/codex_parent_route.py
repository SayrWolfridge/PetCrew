"""Exact parent route for one native Codex child thread; read-only and side-effect free."""
from __future__ import annotations

import hashlib
import json
import re
import sqlite3
from pathlib import Path
from typing import Any
import uuid


_SESSION_PATTERN = re.compile(r"session:[0-9a-f]{64}")
_LIMIT = 2
_BUSY_TIMEOUT_MS = 250

_ROUTE_SQL = (
    "SELECT e.parent_thread_id, "
    "c.id, c.archived, c.thread_source, c.source, "
    "p.id, p.cwd, p.archived, p.thread_source, p.source "
    "FROM thread_spawn_edges e "
    "JOIN threads c ON c.id = e.child_thread_id "
    "JOIN threads p ON p.id = e.parent_thread_id "
    "WHERE e.child_thread_id = ? AND e.status = 'open' "
    "LIMIT 2"
)


def _canonical_uuid(value: Any) -> str | None:
    if not isinstance(value, str) or len(value) != 36:
        return None
    try:
        parsed = uuid.UUID(value)
    except ValueError:
        return None
    return value if str(parsed) == value else None


def _opaque_session(value: Any) -> str | None:
    if not isinstance(value, str):
        return None
    return value if _SESSION_PATTERN.fullmatch(value) else None


def _digest(raw_thread_id: str) -> str:
    return hashlib.sha256(raw_thread_id.encode("utf-8")).hexdigest()


def _matches(raw_thread_id: str, expected_session: str) -> bool:
    return expected_session == "session:" + _digest(raw_thread_id)


def _unarchived(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value == 0


def _guardian(thread_source: Any, source: Any) -> bool:
    if thread_source not in ("subagent", "guardian_review"):
        return False
    if not isinstance(source, str):
        return False
    try:
        parsed = json.loads(source)
    except ValueError:
        return False
    if not isinstance(parsed, dict):
        return False
    subagent = parsed.get("subagent")
    if not isinstance(subagent, dict):
        return False
    other = subagent.get("other")
    return isinstance(other, str) and other == "guardian"


def resolve_native_parent(
    database_path: Any,
    child_thread_id: Any,
    expected_child_session: Any,
    expected_parent_session: Any,
) -> dict[str, Any] | None:
    """Return the exact verified parent route for one child, or None; never a guess."""
    child_id = _canonical_uuid(child_thread_id)
    child_session = _opaque_session(expected_child_session)
    parent_session = _opaque_session(expected_parent_session)
    if child_id is None or child_session is None or parent_session is None:
        return None
    try:
        path = Path(database_path)
        if not path.is_file():
            return None
        path = path.resolve()
        with path.open("rb") as database:
            header = database.read(20)
    except (OSError, TypeError, ValueError):
        return None
    # A read-only SQLite connection can create sidecars for a WAL database.
    # Admit only a valid rollback-journal header before opening SQLite.
    if (len(header) != 20 or header[:16] != b"SQLite format 3\x00"
            or header[18:20] != b"\x01\x01"):
        return None
    try:
        connection = sqlite3.connect(
            path.as_uri() + "?mode=ro", uri=True, timeout=_BUSY_TIMEOUT_MS / 1000
        )
    except (OSError, sqlite3.Error, ValueError):
        return None
    try:
        try:
            connection.execute("PRAGMA query_only=ON")
            connection.execute(f"PRAGMA busy_timeout={_BUSY_TIMEOUT_MS}")
            rows = connection.execute(_ROUTE_SQL, (child_id,)).fetchall()
        except sqlite3.Error:
            return None
    finally:
        connection.close()
    if len(rows) != 1:
        return None
    row = rows[0]
    parent_id = _canonical_uuid(row[0])
    if parent_id is None or row[1] != child_id or row[5] != parent_id:
        return None
    if parent_id == child_id:
        return None
    if not _unarchived(row[2]) or not _unarchived(row[7]):
        return None
    if _guardian(row[3], row[4]) or _guardian(row[8], row[9]):
        return None
    workspace = row[6]
    if not isinstance(workspace, str) or not workspace:
        return None
    if not _matches(child_id, child_session) or not _matches(parent_id, parent_session):
        return None
    return {
        "child_thread_id": child_id,
        "parent_thread_id": parent_id,
        "workspace": workspace,
        "child_session": child_session,
        "parent_session": parent_session,
    }
