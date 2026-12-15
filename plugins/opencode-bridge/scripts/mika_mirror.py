"""One-way CrewMap card to Mika issue projection with a durable SQLite outbox."""

from __future__ import annotations

import json
import sqlite3
from collections.abc import Callable, Iterable, Mapping
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

MAX_TEXT = 2000
MAX_ID = 200

KIND_STAGE = "stage_projection"
KIND_TECHNICAL = "technical_activity"
KINDS = (KIND_STAGE, KIND_TECHNICAL)

STAGE_MAP = {
    "planned": "todo",
    "working": "in_progress",
    "waiting": "blocked",
    "verification": "in_review",
    "done": "done",
}
CARD_TYPES = frozenset({"task", "project", "backlog"})

MANAGED_BY_KIND = {
    KIND_STAGE: ("status", "blocker", "next_action", "attention", "last_change", "done_when"),
    KIND_TECHNICAL: ("technical_phase",),
}
TEXT_FIELDS = ("blocker", "next_action", "attention", "last_change", "done_when")
TECHNICAL_KEY_FIELDS = ("binding_generation", "completion_id", "phase")
EVENT_KEYS = frozenset(
    ("kind", "card_id", "project", "source_revision")
    + TECHNICAL_KEY_FIELDS
    + ("session_id",)
)

STATE_PENDING = "pending"
STATE_OFFLINE = "pending_offline"
STATE_CONFLICT = "conflict"
STATE_UNSUPPORTED = "unsupported"
STATE_CAPABILITY = "unsupported_capability"
STATE_UNCERTAIN = "delivery_uncertain"
STATE_SUPERSEDED = "superseded"
STATE_ACKED = "acked"
STATES = (
    STATE_PENDING,
    STATE_OFFLINE,
    STATE_CONFLICT,
    STATE_UNSUPPORTED,
    STATE_CAPABILITY,
    STATE_UNCERTAIN,
    STATE_SUPERSEDED,
    STATE_ACKED,
)

TRIGGERS = ("event", "reconnect", "manual")
SELECT_STATES = {
    "event": (STATE_PENDING, STATE_OFFLINE),
    "reconnect": (STATE_PENDING, STATE_OFFLINE),
    "manual": (STATE_PENDING, STATE_OFFLINE, STATE_CAPABILITY),
}

ERROR_CLASSES = frozenset(
    (
        "invalid_sink_read",
        "capability_missing",
        "capability_error",
        "unsupported_sink_status",
        "read_unavailable",
        "source_unavailable",
        "source_superseded",
        "human_managed_conflict",
        "foreign_issue_project",
        "revision_conflict",
        "sink_rejected",
        "apply_unavailable",
        "uncertain_apply",
        "unverified_apply",
    )
)

_SCHEMA = """
CREATE TABLE IF NOT EXISTS projections (
    dedupe_key TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    card_id TEXT NOT NULL,
    issue_id TEXT NOT NULL,
    project TEXT NOT NULL,
    source_revision TEXT NOT NULL,
    managed_json TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    state TEXT NOT NULL,
    error_class TEXT NOT NULL DEFAULT '',
    error_type TEXT NOT NULL DEFAULT '',
    expected_issue_revision INTEGER,
    applied_revision INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0,
    intent_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS projections_state ON projections (state);
CREATE TABLE IF NOT EXISTS baselines (
    card_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    managed_json TEXT NOT NULL,
    issue_revision INTEGER,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (card_id, kind)
);
"""


class ConfigError(ValueError):
    pass


def _now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def _bounded(value: Any, limit: int) -> str:
    if value is None:
        return ""
    if not isinstance(value, str):
        return ""
    cleaned = "".join(character for character in value if character.isprintable() or character in "\n\t")
    return cleaned[:limit]


def _identifier(value: Any, field: str) -> str | None:
    if not isinstance(value, str):
        return None
    stripped = value.strip()
    if not stripped or len(stripped) > MAX_ID:
        return None
    if any(not (character.isalnum() or character in "-_.:/@+") for character in stripped):
        return None
    return stripped


def load_config(raw: Mapping[str, Any]) -> dict[str, Any]:
    if not isinstance(raw, Mapping):
        raise ConfigError("config must be an object")
    project = _identifier(raw.get("project"), "project")
    source_project = _identifier(raw.get("source_project"), "source_project")
    if project is None:
        raise ConfigError("config.project is required")
    if source_project is None:
        raise ConfigError("config.source_project is required")
    cards = raw.get("cards")
    sessions = raw.get("sessions", {})
    if not isinstance(cards, Mapping):
        raise ConfigError("config.cards must be an object")
    if not isinstance(sessions, Mapping):
        raise ConfigError("config.sessions must be an object")
    return {
        "project": project,
        "source_project": source_project,
        "cards": dict(cards),
        "sessions": dict(sessions),
    }


class MirrorEngine:
    """Caller-driven projection engine; never starts background work."""

    def __init__(
        self,
        *,
        state_path: str | Path,
        config: Mapping[str, Any],
        source_loader: Callable[[str], Mapping[str, Any] | None] | None = None,
        sink: Any = None,
    ) -> None:
        self._config = load_config(config)
        self._state_path = str(Path(state_path))
        self._source_loader = source_loader
        self._sink = sink
        self._ensure_schema()

    def _connect(self) -> sqlite3.Connection:
        connection = sqlite3.connect(self._state_path, timeout=5.0)
        connection.row_factory = sqlite3.Row
        return connection

    @contextmanager
    def _db(self):
        connection = self._connect()
        try:
            yield connection
            connection.commit()
        except Exception:
            connection.rollback()
            raise
        finally:
            connection.close()

    def _ensure_schema(self) -> None:
        with self._db() as connection:
            connection.executescript(_SCHEMA)

    def _route(self, card_id: str) -> tuple[str | None, str | None]:
        cards = self._config["cards"]
        entry = cards.get(card_id)
        if entry is None:
            return None, "absent_route"
        issue_id: str | None
        if isinstance(entry, str):
            issue_id = _identifier(entry, "issue_id")
        elif isinstance(entry, Mapping):
            issue_id = _identifier(entry.get("issue_id"), "issue_id")
            declared = entry.get("project")
            if declared is not None and _identifier(declared, "project") != self._config["project"]:
                return None, "foreign_project"
        else:
            issue_id = None
        if issue_id is None:
            return None, "ambiguous_mapping"
        for other_card, other_entry in cards.items():
            if other_card == card_id:
                continue
            other_issue = (
                other_entry
                if isinstance(other_entry, str)
                else other_entry.get("issue_id") if isinstance(other_entry, Mapping) else None
            )
            if isinstance(other_issue, str) and other_issue == issue_id:
                return None, "duplicate_mapping"
        return issue_id, None

    def _reject(self, status: str, reason: str) -> dict[str, Any]:
        return {"status": status, "reason": reason, "dedupe_key": "", "state": ""}

    def accept(self, event: Any) -> dict[str, Any]:
        """Validate one normalized event and persist its intent, or fail closed."""
        if not isinstance(event, Mapping):
            return self._reject("rejected", "invalid_event")
        kind = event.get("kind")
        if kind not in KINDS:
            return self._reject("rejected", "invalid_event")
        card_id = _identifier(event.get("card_id"), "card_id")
        if card_id is None:
            return self._reject("rejected", "invalid_event")
        issue_id, route_error = self._route(card_id)
        if route_error is not None:
            return self._reject("rejected", route_error)
        event_project = event.get("project")
        if event_project is not None and _identifier(event_project, "project") != self._config["source_project"]:
            return self._reject("rejected", "foreign_project")

        source_revision = ""
        if kind == KIND_STAGE:
            source_revision = _identifier(event.get("source_revision"), "source_revision")
            if source_revision is None:
                return self._reject("rejected", "invalid_event")
            dedupe_key = f"semantic:{card_id}:{source_revision}:{kind}"
        else:
            parts = {}
            for field in TECHNICAL_KEY_FIELDS:
                value = _identifier(event.get(field), field)
                if value is None:
                    return self._reject("rejected", "invalid_event")
                parts[field] = value
            session_id = event.get("session_id")
            if session_id is not None:
                if not isinstance(session_id, str):
                    return self._reject("rejected", "invalid_event")
                mapped_session = self._config["sessions"].get(session_id)
                if mapped_session != card_id:
                    return self._reject("rejected", "unmapped_session")
            declared_revision = event.get("source_revision")
            if declared_revision is not None and _identifier(declared_revision, "source_revision") is None:
                return self._reject("rejected", "invalid_event")
            dedupe_key = (
                f"technical:{card_id}:{parts['binding_generation']}"
                f":{parts['completion_id']}:{parts['phase']}"
            )

        with self._db() as connection:
            existing = connection.execute(
                "SELECT state FROM projections WHERE dedupe_key = ?", (dedupe_key,)
            ).fetchone()
            if existing is not None:
                return {"status": "duplicate", "reason": existing["state"], "dedupe_key": dedupe_key, "state": existing["state"]}
            card = self._load_card(card_id)
            if card is self._LOADER_UNAVAILABLE:
                return self._reject("rejected", "source_unavailable")
            if card is None:
                return self._reject("rejected", "unknown_card")
            if card.get("card_id") != card_id:
                return self._reject("rejected", "unknown_card")
            if _identifier(card.get("project"), "project") != self._config["source_project"]:
                return self._reject("rejected", "foreign_project")
            card_type = card.get("type")
            if not isinstance(card_type, str) or card_type not in CARD_TYPES:
                return self._reject("rejected", "unsupported_card_type")
            card_revision = _identifier(card.get("revision"), "revision")
            if card_revision is None:
                return self._reject("rejected", "invalid_event")
            if kind == KIND_STAGE:
                if card_revision != source_revision:
                    return self._reject("stale", f"observed:{source_revision}")
                if card_type != "task":
                    return self._hold(connection, kind, card_id, issue_id, card_revision, {}, dedupe_key, "unsupported_card_type")
                managed, held = self._project_stage(card)
                if held is not None:
                    return self._hold(connection, kind, card_id, issue_id, card_revision, {}, dedupe_key, held)
            else:
                declared = event.get("source_revision")
                if declared is not None and _identifier(declared, "source_revision") != card_revision:
                    return self._reject("stale", f"observed:{_identifier(declared, 'source_revision')}")
                source_revision = card_revision
                managed = {"technical_phase": parts["phase"]}
            created = _now()
            try:
                connection.execute(
                    "INSERT INTO projections (dedupe_key, kind, card_id, issue_id, project, source_revision, "
                    "managed_json, idempotency_key, state, error_class, error_type, attempts, created_at, updated_at) "
                    "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, '', '', 0, ?, ?)",
                    (
                        dedupe_key,
                        kind,
                        card_id,
                        issue_id,
                        self._config["project"],
                        source_revision,
                        json.dumps(managed, ensure_ascii=False, sort_keys=True, separators=(",", ":")),
                        dedupe_key,
                        STATE_PENDING,
                        created,
                        created,
                    ),
                )
            except sqlite3.IntegrityError:
                connection.rollback()
                existing_row = connection.execute(
                    "SELECT state FROM projections WHERE dedupe_key = ?", (dedupe_key,)
                ).fetchone()
                if existing_row is None:
                    raise
                return {
                    "status": "duplicate",
                    "reason": existing_row["state"],
                    "dedupe_key": dedupe_key,
                    "state": existing_row["state"],
                }
        return {"status": "accepted", "reason": "", "dedupe_key": dedupe_key, "state": STATE_PENDING}

    _LOADER_UNAVAILABLE = object()

    def _load_card(self, card_id: str):
        if self._source_loader is None:
            return self._LOADER_UNAVAILABLE
        try:
            card = self._source_loader(card_id)
        except Exception:
            return self._LOADER_UNAVAILABLE
        if card is None:
            return None
        if not isinstance(card, Mapping):
            return self._LOADER_UNAVAILABLE
        return dict(card)

    def _project_stage(self, card: Mapping[str, Any]) -> tuple[dict[str, str], str | None]:
        stage = card.get("stage")
        if not isinstance(stage, str) or stage not in STAGE_MAP:
            return {}, "unsupported_stage"
        managed = {"status": STAGE_MAP[stage]}
        for field in TEXT_FIELDS:
            managed[field] = _bounded(card.get(field), MAX_TEXT)
        return managed, None

    def _hold(
        self,
        connection: sqlite3.Connection,
        kind: str,
        card_id: str,
        issue_id: str,
        source_revision: str,
        managed: dict[str, str],
        dedupe_key: str,
        error_class: str,
    ) -> dict[str, Any]:
        created = _now()
        connection.execute(
            "INSERT INTO projections (dedupe_key, kind, card_id, issue_id, project, source_revision, "
            "managed_json, idempotency_key, state, error_class, error_type, attempts, created_at, updated_at) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '', 0, ?, ?)",
            (
                dedupe_key,
                kind,
                card_id,
                issue_id,
                self._config["project"],
                source_revision,
                json.dumps(managed, ensure_ascii=False, sort_keys=True, separators=(",", ":")),
                dedupe_key,
                STATE_UNSUPPORTED,
                error_class,
                created,
                created,
            ),
        )
        return {"status": "unsupported", "reason": error_class, "dedupe_key": dedupe_key, "state": STATE_UNSUPPORTED}

    def inspect_pending(self, limit: int = 200) -> list[dict[str, Any]]:
        """Return non-acked rows as bounded, allowlisted records."""
        bounded_limit = max(0, min(int(limit), 1000))
        rows: list[dict[str, Any]] = []
        with self._db() as connection:
            found = connection.execute(
                "SELECT dedupe_key, kind, card_id, issue_id, project, source_revision, managed_json, "
                "idempotency_key, state, error_class, error_type, expected_issue_revision, applied_revision, "
                "attempts, intent_at, created_at, updated_at FROM projections WHERE state != ? "
                "ORDER BY created_at, dedupe_key LIMIT ?",
                (STATE_ACKED, bounded_limit),
            ).fetchall()
        for row in found:
            record = dict(row)
            try:
                record["managed"] = json.loads(record.pop("managed_json"))
            except (TypeError, ValueError):
                record["managed"] = {}
            rows.append(record)
        return rows

    def deliver_batch(self, trigger: str, limit: int = 50, *, dedupe_key: str | None = None) -> dict[str, Any]:
        """Deliver one bounded batch after an explicit caller trigger."""
        if trigger not in TRIGGERS:
            raise ValueError("unsupported trigger")
        bounded_limit = max(0, min(int(limit), 500))
        report = {
            "trigger": trigger,
            "considered": 0,
            "applied": 0,
            "acked": 0,
            "offline": 0,
            "conflict": 0,
            "uncertain": 0,
            "unsupported_capability": 0,
            "unsupported_status": 0,
            "source_unavailable": 0,
            "superseded": 0,
        }
        if dedupe_key is not None and (
            not isinstance(dedupe_key, str) or not dedupe_key
            or len(dedupe_key) > 4 * MAX_ID + 64
            or any(not (character.isalnum() or character in "-_.:/@+") for character in dedupe_key)
        ):
            report["invalid_key"] = True
            return report
        if self._sink is None:
            report["transport_missing"] = True
            return report
        states = SELECT_STATES[trigger]
        placeholders = ",".join("?" for _ in states)
        key_filter = " AND dedupe_key = ?" if dedupe_key is not None else ""
        arguments = (*states, dedupe_key, bounded_limit) if dedupe_key is not None else (*states, bounded_limit)
        with self._db() as connection:
            rows = connection.execute(
                f"SELECT * FROM projections WHERE state IN ({placeholders}){key_filter} "
                "ORDER BY created_at, dedupe_key LIMIT ?",
                arguments,
            ).fetchall()
            for row in rows:
                report["considered"] += 1
                bucket, applied = self._deliver_row(connection, row)
                report[bucket] += 1
                if applied:
                    report["applied"] += 1
        return report

    def _freshness(self, connection: sqlite3.Connection, row: sqlite3.Row) -> str | None:
        """Revalidate the explicit source card before any outbound stage apply."""
        card = self._load_card(row["card_id"])
        now = _now()
        if card is self._LOADER_UNAVAILABLE:
            updated = connection.execute(
                "UPDATE projections SET error_class = ?, error_type = ?, updated_at = ? "
                "WHERE dedupe_key = ? AND state = ? AND attempts = ?",
                ("source_unavailable", "source_load_failed", now, row["dedupe_key"], row["state"], row["attempts"]),
            )
            connection.commit()
            return "source_unavailable" if updated.rowcount == 1 else "uncertain"
        mismatch: str | None = None
        if card is None or card.get("card_id") != row["card_id"]:
            mismatch = "card_id"
        elif _identifier(card.get("project"), "project") != self._config["source_project"]:
            mismatch = "project"
        elif card.get("type") != "task":
            mismatch = "type"
        elif _identifier(card.get("revision"), "revision") != row["source_revision"]:
            mismatch = "revision"
        if mismatch is None:
            return None
        updated = connection.execute(
            "UPDATE projections SET state = ?, error_class = ?, error_type = ?, updated_at = ? "
            "WHERE dedupe_key = ? AND state = ? AND attempts = ?",
            (STATE_SUPERSEDED, "source_superseded", mismatch, now, row["dedupe_key"], row["state"], row["attempts"]),
        )
        connection.commit()
        return "superseded" if updated.rowcount == 1 else "uncertain"

    def _deliver_row(self, connection: sqlite3.Connection, row: sqlite3.Row) -> tuple[str, bool]:
        sink = self._sink
        if row["kind"] == KIND_STAGE:
            freshness = self._freshness(connection, row)
            if freshness is not None:
                return freshness, False
        try:
            capabilities = sink.capabilities()
        except Exception as error:
            return self._retain(connection, row, STATE_CAPABILITY, "capability_error", error, expected_state=row["state"], expected_attempts=row["attempts"])
        if not isinstance(capabilities, Mapping):
            return self._retain(connection, row, STATE_CAPABILITY, "capability_error", expected_state=row["state"], expected_attempts=row["attempts"])
        if capabilities.get("atomic_revision_check") is not True or capabilities.get("no_start") is not True:
            return self._retain(connection, row, STATE_CAPABILITY, "capability_missing", expected_state=row["state"], expected_attempts=row["attempts"])
        statuses = capabilities.get("statuses")
        if isinstance(statuses, str) or not isinstance(statuses, Iterable):
            return self._retain(connection, row, STATE_CAPABILITY, "capability_error", expected_state=row["state"], expected_attempts=row["attempts"])
        supported_statuses = set(statuses)
        managed = self._managed(row)
        target_status = managed.get("status")
        if target_status is not None and target_status not in supported_statuses:
            return self._retain(connection, row, STATE_UNSUPPORTED, "unsupported_sink_status", expected_state=row["state"], expected_attempts=row["attempts"])
        try:
            issue = sink.read(row["issue_id"])
        except Exception as error:
            return self._retain(connection, row, STATE_OFFLINE, "read_unavailable", error, expected_state=row["state"], expected_attempts=row["attempts"])
        if issue is None:
            return self._retain(connection, row, STATE_OFFLINE, "read_unavailable", expected_state=row["state"], expected_attempts=row["attempts"])
        if not isinstance(issue, Mapping):
            return self._retain(connection, row, STATE_CAPABILITY, "invalid_sink_read", expected_state=row["state"], expected_attempts=row["attempts"])
        if issue.get("id") != row["issue_id"]:
            return self._retain(connection, row, STATE_CAPABILITY, "invalid_sink_read", expected_state=row["state"], expected_attempts=row["attempts"])
        if issue.get("project") != row["project"]:
            return self._retain(connection, row, STATE_CONFLICT, "foreign_issue_project", expected_state=row["state"], expected_attempts=row["attempts"])
        expected_revision = issue.get("revision")
        if not isinstance(expected_revision, int) or isinstance(expected_revision, bool) or expected_revision < 0:
            return self._retain(connection, row, STATE_CAPABILITY, "invalid_sink_read", expected_state=row["state"], expected_attempts=row["attempts"])
        current_managed = issue.get("managed")
        if not isinstance(current_managed, Mapping):
            return self._retain(connection, row, STATE_CAPABILITY, "invalid_sink_read", expected_state=row["state"], expected_attempts=row["attempts"])
        baseline = self._baseline(connection, row["card_id"], row["kind"])
        if baseline is not None and self._normalize(baseline, row["kind"]) != self._normalize(current_managed, row["kind"]):
            return self._retain(connection, row, STATE_CONFLICT, "human_managed_conflict", expected_state=row["state"], expected_attempts=row["attempts"])
        human = issue.get("human")
        if human is not None and not isinstance(human, Mapping):
            return self._retain(connection, row, STATE_CAPABILITY, "invalid_sink_read", expected_state=row["state"], expected_attempts=row["attempts"])
        intent_at = _now()
        updated = connection.execute(
            "UPDATE projections SET state = ?, expected_issue_revision = ?, intent_at = ?, "
            "attempts = attempts + 1, updated_at = ?, error_class = '', error_type = '' "
            "WHERE dedupe_key = ? AND state = ? AND attempts = ?",
            (
                STATE_UNCERTAIN,
                expected_revision,
                intent_at,
                intent_at,
                row["dedupe_key"],
                row["state"],
                row["attempts"],
            ),
        )
        if updated.rowcount != 1:
            return "uncertain", False
        connection.commit()
        try:
            response = sink.apply(
                row["issue_id"],
                expected_revision,
                dict(managed),
                row["idempotency_key"],
            )
        except Exception as error:
            return self._retain(connection, row, STATE_UNCERTAIN, "uncertain_apply", error, expected_state=STATE_UNCERTAIN, expected_attempts=row["attempts"] + 1)
        if not isinstance(response, Mapping):
            return self._retain(connection, row, STATE_UNCERTAIN, "unverified_apply", expected_state=STATE_UNCERTAIN, expected_attempts=row["attempts"] + 1)
        outcome = response.get("outcome")
        if outcome == "applied":
            verified, error_class = self._verify_applied(response, row, expected_revision, managed, human)
            if not verified:
                return self._retain(connection, row, STATE_UNCERTAIN, error_class, expected_state=STATE_UNCERTAIN, expected_attempts=row["attempts"] + 1)
            return self._ack(connection, row, response)
        if outcome == "unavailable":
            return self._retain(connection, row, STATE_OFFLINE, "apply_unavailable", expected_state=STATE_UNCERTAIN, expected_attempts=row["attempts"] + 1)
        if outcome == "conflict":
            return self._retain(connection, row, STATE_CONFLICT, "revision_conflict", expected_state=STATE_UNCERTAIN, expected_attempts=row["attempts"] + 1)
        if outcome == "rejected":
            return self._retain(connection, row, STATE_CONFLICT, "sink_rejected", expected_state=STATE_UNCERTAIN, expected_attempts=row["attempts"] + 1)
        return self._retain(connection, row, STATE_UNCERTAIN, "uncertain_apply", expected_state=STATE_UNCERTAIN, expected_attempts=row["attempts"] + 1)

    def _verify_applied(
        self,
        response: Mapping[str, Any],
        row: sqlite3.Row,
        expected_revision: int,
        managed: Mapping[str, str],
        human: Mapping[str, Any] | None,
    ) -> tuple[bool, str]:
        if response.get("id") != row["issue_id"]:
            return False, "unverified_apply"
        if response.get("project") != row["project"]:
            return False, "unverified_apply"
        revision = response.get("revision")
        if isinstance(revision, bool) or not isinstance(revision, int) or revision <= expected_revision:
            return False, "unverified_apply"
        applied_managed = response.get("managed")
        if not isinstance(applied_managed, Mapping):
            return False, "unverified_apply"
        if self._normalize(applied_managed, row["kind"]) != self._normalize(managed, row["kind"]):
            return False, "unverified_apply"
        if human is not None and response.get("human") != human:
            return False, "unverified_apply"
        return True, ""

    def _ack(self, connection: sqlite3.Connection, row: sqlite3.Row, response: Mapping[str, Any]) -> tuple[str, bool]:
        """Ack only when the pre-claim snapshot still owns the current attempt.

        `row` is the snapshot taken at selection, before the claim; the successful
        claim owns exactly ``row["attempts"] + 1``. A late caller holding an older
        snapshot must never close a newer attempt's row or baseline.
        """
        now = _now()
        revision = response.get("revision") if isinstance(response.get("revision"), int) else None
        updated = connection.execute(
            "UPDATE projections SET state = ?, applied_revision = ?, expected_issue_revision = NULL, "
            "intent_at = NULL, error_class = '', error_type = '', updated_at = ? "
            "WHERE dedupe_key = ? AND state = ? AND attempts = ?",
            (STATE_ACKED, revision, now, row["dedupe_key"], STATE_UNCERTAIN, row["attempts"] + 1),
        )
        if updated.rowcount != 1:
            return "uncertain", False
        connection.execute(
            "INSERT INTO baselines (card_id, kind, managed_json, issue_revision, updated_at) "
            "VALUES (?, ?, ?, ?, ?) ON CONFLICT (card_id, kind) DO UPDATE SET "
            "managed_json = excluded.managed_json, issue_revision = excluded.issue_revision, "
            "updated_at = excluded.updated_at",
            (
                row["card_id"],
                row["kind"],
                json.dumps(self._managed(row), ensure_ascii=False, sort_keys=True, separators=(",", ":")),
                revision,
                now,
            ),
        )
        connection.commit()
        return "acked", True

    def _retain(
        self,
        connection: sqlite3.Connection,
        row: sqlite3.Row,
        state: str,
        error_class: str,
        error: Exception | None = None,
        *,
        expected_state: str,
        expected_attempts: int,
    ) -> tuple[str, bool]:
        """Retain only while the caller still owns the observed attempt generation."""
        if error_class not in ERROR_CLASSES:
            error_class = "uncertain_apply"
        error_type = type(error).__name__ if error is not None else ""
        updated = connection.execute(
            "UPDATE projections SET state = ?, error_class = ?, error_type = ?, updated_at = ? "
            "WHERE dedupe_key = ? AND state = ? AND attempts = ?",
            (state, error_class, error_type[:64], _now(), row["dedupe_key"], expected_state, expected_attempts),
        )
        connection.commit()
        if updated.rowcount != 1:
            return "uncertain", False
        return {
            STATE_OFFLINE: "offline",
            STATE_CONFLICT: "conflict",
            STATE_UNCERTAIN: "uncertain",
            STATE_CAPABILITY: "unsupported_capability",
            STATE_UNSUPPORTED: "unsupported_status",
        }[state], False

    def _managed(self, row: sqlite3.Row) -> dict[str, str]:
        try:
            payload = json.loads(row["managed_json"])
        except (TypeError, ValueError):
            return {}
        if not isinstance(payload, dict):
            return {}
        allowed = MANAGED_BY_KIND.get(row["kind"], ())
        return {key: _bounded(payload.get(key), MAX_TEXT) for key in allowed}

    def _normalize(self, managed: Mapping[str, Any], kind: str) -> dict[str, str]:
        allowed = MANAGED_BY_KIND.get(kind, ())
        return {key: _bounded(managed.get(key), MAX_TEXT) for key in allowed}

    def _baseline(self, connection: sqlite3.Connection, card_id: str, kind: str) -> dict[str, str] | None:
        row = connection.execute(
            "SELECT managed_json FROM baselines WHERE card_id = ? AND kind = ?", (card_id, kind)
        ).fetchone()
        if row is None:
            return None
        try:
            payload = json.loads(row["managed_json"])
        except (TypeError, ValueError):
            return None
        if not isinstance(payload, dict):
            return None
        return payload

    def _receipt_reason(
        self,
        result: Mapping[str, Any],
        row: sqlite3.Row,
        dedupe_key: str,
    ) -> str | None:
        """Return why a lookup receipt is not exact evidence, or None when it is."""
        echoed = result.get("idempotency_key")
        if not isinstance(echoed, str) or echoed != dedupe_key:
            return "idempotency_key"
        if result.get("id") != row["issue_id"]:
            return "issue_id"
        if result.get("project") != row["project"]:
            return "project"
        managed = result.get("managed")
        if not isinstance(managed, Mapping):
            return "managed"
        if self._normalize(managed, row["kind"]) != self._normalize(self._managed(row), row["kind"]):
            return "managed"
        revision = result.get("revision")
        if isinstance(revision, bool) or not isinstance(revision, int):
            return "revision"
        expected = row["expected_issue_revision"]
        if isinstance(expected, bool) or not isinstance(expected, int) or revision <= expected:
            return "revision"
        return None

    def resolve_uncertain(self, dedupe_key: str) -> dict[str, Any]:
        """Resolve one uncertain row through the exact idempotency-key lookup."""
        if not isinstance(dedupe_key, str) or not dedupe_key:
            return {"status": "not_uncertain"}
        sink = self._sink
        lookup = getattr(sink, "lookup", None) if sink is not None else None
        if not callable(lookup):
            return {"status": "lookup_unavailable"}
        with self._db() as connection:
            row = connection.execute(
                "SELECT * FROM projections WHERE dedupe_key = ?", (dedupe_key,)
            ).fetchone()
            if row is None or row["state"] != STATE_UNCERTAIN:
                return {"status": "not_uncertain"}
            owner_attempts = row["attempts"]
            owner_intent = row["intent_at"]
            try:
                result = lookup(dedupe_key)
            except Exception:
                return {"status": "lookup_unavailable"}
            if not isinstance(result, Mapping):
                return {"status": "lookup_unavailable"}
            outcome = result.get("status")
            if outcome == "absent":
                updated = connection.execute(
                    "UPDATE projections SET state = ?, expected_issue_revision = NULL, intent_at = NULL, "
                    "error_class = '', error_type = '', updated_at = ? "
                    "WHERE dedupe_key = ? AND state = ? AND attempts = ? AND intent_at IS ?",
                    (STATE_PENDING, _now(), dedupe_key, STATE_UNCERTAIN, owner_attempts, owner_intent),
                )
                if updated.rowcount != 1:
                    return {"status": "not_uncertain"}
                connection.commit()
                return {"status": "pending"}
            if outcome != "applied":
                return {"status": "lookup_unavailable"}
            reason = self._receipt_reason(result, row, dedupe_key)
            if reason is not None:
                return {"status": "lookup_mismatch", "reason": reason}
            revision = result.get("revision")
            updated = connection.execute(
                "UPDATE projections SET state = ?, applied_revision = ?, expected_issue_revision = NULL, "
                "intent_at = NULL, error_class = '', error_type = '', updated_at = ? "
                "WHERE dedupe_key = ? AND state = ? AND attempts = ? AND intent_at IS ?",
                (STATE_ACKED, revision, _now(), dedupe_key, STATE_UNCERTAIN, owner_attempts, owner_intent),
            )
            if updated.rowcount != 1:
                return {"status": "not_uncertain"}
            connection.execute(
                "INSERT INTO baselines (card_id, kind, managed_json, issue_revision, updated_at) "
                "VALUES (?, ?, ?, ?, ?) ON CONFLICT (card_id, kind) DO UPDATE SET "
                "managed_json = excluded.managed_json, issue_revision = excluded.issue_revision, "
                "updated_at = excluded.updated_at",
                (
                    row["card_id"],
                    row["kind"],
                    row["managed_json"],
                    revision,
                    _now(),
                ),
            )
            connection.commit()
            return {"status": "acked"}
