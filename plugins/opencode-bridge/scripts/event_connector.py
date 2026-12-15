"""Isolated connector core. The existing Reader and Relay own runtime wiring."""

from __future__ import annotations

from contextlib import closing
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from hashlib import sha256
import hmac
import json
from pathlib import Path
import re
import sqlite3
from typing import Callable, Mapping
from uuid import UUID

from desktop_queue import QueueEvidence


MAX_EVENT_BYTES = 1024
IDENTIFIER = re.compile(r"[a-z][a-z0-9_.-]{0,63}")
EVENT_KEY = re.compile(r"[0-9a-f]{32}")
SOURCE_TOKEN = re.compile(r"[A-Za-z0-9_-]{32,256}")
TIMESTAMP = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]{1,6})?Z")
FIELDS = {"schema_version", "event_type", "occurred_at", "event_key"}


class Rejected(ValueError):
    def __init__(self, status: int, code: str):
        super().__init__(code)
        self.status = status


def canonical_uuid(value: str | None) -> bool:
    try:
        return isinstance(value, str) and str(UUID(value)) == value
    except ValueError:
        return False


def utc(value: str) -> datetime:
    if not isinstance(value, str) or not TIMESTAMP.fullmatch(value):
        raise ValueError("expected an RFC 3339 UTC timestamp")
    return datetime.fromisoformat(value)


def unique_fields(pairs: list[tuple[str, object]]) -> dict[str, object]:
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("duplicate field")
    return fields


def event_identity(route_id: str, event_key: str) -> str:
    return "wake:" + sha256(f"{route_id}\0{event_key}".encode()).hexdigest()


@dataclass(frozen=True)
class Route:
    source_id: str
    event_type: str
    project_id: str
    route_id: str
    generation: int
    target_thread_id: str
    workspace: Path
    activated_at: str

    def __post_init__(self) -> None:
        identifiers = (self.source_id, self.event_type, self.project_id, self.route_id)
        if (not all(isinstance(value, str) and IDENTIFIER.fullmatch(value) for value in identifiers)
                or type(self.generation) is not int or self.generation < 1
                or not canonical_uuid(self.target_thread_id) or not self.workspace.is_absolute()):
            raise ValueError("invalid registered route")
        utc(self.activated_at)


@dataclass(frozen=True)
class IntakeReceipt:
    status: int
    event_id: str
    state: str


@dataclass(frozen=True)
class Delivery:
    event_id: str
    event_type: str
    event_key: str
    target_thread_id: str
    workspace: Path

    def message(self) -> str:
        return (f"Событие PetCrew {self.event_type}. Ключ {self.event_key}. "
                f"Идентификатор события {self.event_id}. Обработай по правилам проекта.")


class EventConnector:
    def __init__(self, journal: Path, routes: list[Route], secret_digests: Mapping[str, bytes],
                 *, clock: Callable[[], datetime] = lambda: datetime.now(UTC),
                 max_records: int = 4096):
        self.journal = journal
        self.routes = {(route.source_id, route.event_type): route for route in routes}
        self.secret_digests = dict(secret_digests)
        self.clock = clock
        self.max_records = max_records
        digests = self.secret_digests.values()
        project_events = {(route.project_id, route.event_type) for route in routes}
        if (len(self.routes) != len(routes) or len({route.route_id for route in routes}) != len(routes)
                or len(project_events) != len(routes)
                or any(not isinstance(digest, bytes) or len(digest) != 32 for digest in digests)
                or len(set(digests)) != len(digests)
                or set(self.secret_digests) != {route.source_id for route in routes}
                or type(max_records) is not int or max_records < 1):
            raise ValueError("invalid source or duplicate route registration")
        self.initialize()

    def initialize(self) -> None:
        with closing(self.connect()) as db, db:
            db.execute("""CREATE TABLE IF NOT EXISTS events (
                event_id TEXT PRIMARY KEY,
                event_type TEXT NOT NULL,
                event_key TEXT NOT NULL,
                occurred_at TEXT NOT NULL,
                source_id TEXT NOT NULL,
                project_id TEXT NOT NULL,
                route_id TEXT NOT NULL,
                generation INTEGER NOT NULL,
                target_thread_id TEXT NOT NULL,
                workspace TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN ('pending','submitting','queued','uncertain','received')),
                queue_message_id TEXT UNIQUE
            )""")

    def connect(self) -> sqlite3.Connection:
        db = sqlite3.connect(self.journal, timeout=5)
        db.row_factory = sqlite3.Row
        return db

    def authorized(self, source_id: str, token: str) -> bool:
        expected = self.secret_digests.get(source_id)
        return (expected is not None and isinstance(token, str) and bool(SOURCE_TOKEN.fullmatch(token))
                and hmac.compare_digest(expected, sha256(token.encode("ascii")).digest()))

    def intake(self, source_id: str, token: str, raw: bytes) -> IntakeReceipt:
        if not self.authorized(source_id, token):
            raise Rejected(401, "unauthorized_source")
        if len(raw) > MAX_EVENT_BYTES:
            raise Rejected(413, "event_too_large")
        try:
            value = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_fields)
            if (not isinstance(value, dict) or set(value) != FIELDS
                    or type(value["schema_version"]) is not int or value["schema_version"] != 1
                    or not isinstance(value["event_type"], str) or not IDENTIFIER.fullmatch(value["event_type"])
                    or not isinstance(value["event_key"], str) or not EVENT_KEY.fullmatch(value["event_key"])):
                raise ValueError("unexpected event fields")
            occurred = utc(value["occurred_at"])
        except (ValueError, RecursionError) as error:
            raise Rejected(400, "invalid_event") from error
        route = self.routes.get((source_id, value["event_type"]))
        if route is None:
            raise Rejected(403, "unregistered_route")
        return self.store_event(route, value["event_key"], occurred)

    def store_event(self, route: Route, event_key: str, occurred: datetime) -> IntakeReceipt:
        event_id = event_identity(route.route_id, event_key)
        occurred_text = occurred.isoformat(timespec="microseconds").replace("+00:00", "Z")
        try:
            with closing(self.connect()) as db, db:
                db.execute("BEGIN IMMEDIATE")
                prior = db.execute("SELECT * FROM events WHERE event_id = ?", (event_id,)).fetchone()
                if prior is not None:
                    if (prior["source_id"], prior["project_id"], prior["event_type"], prior["occurred_at"]) != (
                            route.source_id, route.project_id, route.event_type, occurred_text):
                        raise Rejected(409, "event_key_conflict")
                    return IntakeReceipt(200, event_id, prior["state"])
                if occurred < utc(route.activated_at):
                    raise Rejected(422, "before_activation")
                if occurred > self.clock() + timedelta(minutes=5):
                    raise Rejected(422, "future_timestamp")
                if db.execute("SELECT count(*) FROM events").fetchone()[0] >= self.max_records:
                    raise Rejected(503, "journal_capacity")
                db.execute("""INSERT INTO events VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', NULL)""", (
                    event_id, route.event_type, event_key, occurred_text, route.source_id, route.project_id,
                    route.route_id, route.generation, route.target_thread_id, str(route.workspace)))
        except sqlite3.Error as error:
            raise Rejected(503, "journal_unavailable") from error
        return IntakeReceipt(202, event_id, "pending")

    def pending(self, target_thread_id: str | None = None) -> list[str]:
        with closing(self.connect()) as db:
            rows = db.execute("""SELECT event_id FROM events WHERE state = 'pending'
                AND (? IS NULL OR target_thread_id = ?) ORDER BY rowid""",
                (target_thread_id, target_thread_id))
            return [row[0] for row in rows]

    def recover(self) -> int:
        """Run once at single-writer startup, before any dispatch can begin."""
        with closing(self.connect()) as db, db:
            return db.execute("UPDATE events SET state = 'uncertain' WHERE state = 'submitting'").rowcount

    def dispatch(self, event_id: str, submit: Callable[[Delivery], QueueEvidence]) -> str | None:
        with closing(self.connect()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            row = db.execute("SELECT * FROM events WHERE event_id = ?", (event_id,)).fetchone()
            if row is None or row["state"] != "pending":
                return None
            route = self.routes.get((row["source_id"], row["event_type"]))
            if route is None or (route.project_id, route.route_id, route.generation, route.target_thread_id,
                                 str(route.workspace)) != (row["project_id"], row["route_id"], row["generation"],
                                                          row["target_thread_id"], row["workspace"]) or (
                    utc(row["occurred_at"]) < utc(route.activated_at)):
                return "route_changed"
            db.execute("UPDATE events SET state = 'submitting' WHERE event_id = ?", (event_id,))
        delivery = Delivery(event_id, row["event_type"], row["event_key"], route.target_thread_id, route.workspace)
        try:
            evidence = submit(delivery)
        except Exception:
            evidence = None
        state, receipt = "uncertain", None
        if isinstance(evidence, QueueEvidence):
            if evidence.accepted is True and evidence.spawned is True and canonical_uuid(evidence.queue_message_id):
                state, receipt = "queued", evidence.queue_message_id
            elif evidence.accepted is False and evidence.spawned is False:
                state = "pending"
        with closing(self.connect()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            if receipt is not None and db.execute("SELECT 1 FROM events WHERE queue_message_id = ?", (receipt,)).fetchone():
                state, receipt = "uncertain", None
            db.execute("""UPDATE events SET state = ?, queue_message_id = ?
                WHERE event_id = ? AND state = 'submitting'""", (state, receipt, event_id))
        return state

    def confirm_received(self, event_id: str, thread_id: str, queue_message_id: str,
                         verify: Callable[[str, str, str], bool]) -> bool:
        """The runtime supplies an independent exact-thread receipt verifier."""
        if not canonical_uuid(queue_message_id):
            return False
        with closing(self.connect()) as db:
            row = db.execute("SELECT * FROM events WHERE event_id = ?", (event_id,)).fetchone()
        if (row is None or row["target_thread_id"] != thread_id
                or row["state"] not in {"queued", "uncertain", "received"}
                or row["queue_message_id"] not in {None, queue_message_id}):
            return False
        if row["state"] == "received":
            return True
        if verify(event_id, thread_id, queue_message_id) is not True:
            return False
        with closing(self.connect()) as db, db:
            db.execute("BEGIN IMMEDIATE")
            if db.execute("SELECT 1 FROM events WHERE queue_message_id = ? AND event_id != ?",
                          (queue_message_id, event_id)).fetchone():
                return False
            return db.execute("""UPDATE events SET state = 'received', queue_message_id = ?
                WHERE event_id = ? AND target_thread_id = ? AND state IN ('queued', 'uncertain', 'received')
                AND (queue_message_id IS NULL OR queue_message_id = ?)""",
                (queue_message_id, event_id, thread_id, queue_message_id)).rowcount == 1
