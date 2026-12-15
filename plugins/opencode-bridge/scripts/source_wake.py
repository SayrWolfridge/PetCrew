"""Offline coalesced source-return wake state.

`SourceWakeState` is a pure metadata state object for one return source. It has
no network, subprocess, thread, timer, database or file behaviour and keeps no
module-level mutable state. The caller supplies an already validated source UUID,
canonical job identities, current binding generations and sanitized receipt
metadata; every argument is revalidated here and source isolation is enforced.

The contract for the parent adapter lives in docs/RELAY_COALESCED_RETURN.md.
"""

from __future__ import annotations

import json
import re
import uuid
from typing import Any

__all__ = [
    "MAX_PENDING_IDENTITIES",
    "SourceWakeState",
    "SourceWakeValueError",
]

STATE_VERSION = 1
SOURCE_PROVIDERS = ("opencode", "codex", "cowork")
COMPLETION_ID_PATTERN = re.compile(r"^completion:[0-9a-f]{64}$")
MAX_PENDING_IDENTITIES = 512
MAX_RETAINED_JOB_IDS = 512
MAX_CLOSED_NOTICES = 64
MAX_TERMINAL_TOKENS = 256
MAX_IDENTITY_CHARS = 200
MAX_METADATA_CHARS = 1024
NOTICE_QUEUE_STATES = ("prepared", "queued", "uncertain", "retained_manual")
RECEIPT_STATES = ("pending", "acknowledged", "archived")
ARCHIVE_REASONS = ("historical_failed", "historical_empty")
SHA256_PATTERN = re.compile(r"^[0-9a-f]{64}$")
IDENTITY_FIELDS = ("provider", "completion_id", "binding_generation", "job_id")
RECEIPT_FIELDS = IDENTITY_FIELDS + ("workspace", "session")
NOTICE_FIELDS = (
    "notice_id",
    "source_id",
    "seq",
    "receipts",
    "queue_state",
    "queue_message_id",
    "consumed",
    "closed",
    "delivery_observed",
    "retryable_no_spawn",
    "retry_attempted",
)


class SourceWakeValueError(ValueError):
    """Invalid argument, source mismatch, or inconsistent duplicate identity."""


def _has_control_chars(value: str) -> bool:
    return any(ord(character) < 32 or ord(character) == 127 for character in value)


def _is_uuid_token(value: Any) -> bool:
    if not isinstance(value, str) or not value:
        return False
    try:
        parsed = uuid.UUID(value)
    except (AttributeError, TypeError, ValueError):
        return False
    return value in (str(parsed), parsed.hex)


def _require_token(value: Any, name: str) -> str:
    if (
        not isinstance(value, str)
        or not value
        or len(value) > MAX_IDENTITY_CHARS
        or _has_control_chars(value)
    ):
        raise SourceWakeValueError(f"{name} must be a non-empty bounded token")
    return value


def _require_source(own_source_id: str, source_id: Any) -> None:
    if not isinstance(source_id, str) or not _is_uuid_token(source_id):
        raise SourceWakeValueError("source_id must be a canonical UUID string")
    if source_id != own_source_id:
        raise SourceWakeValueError("source_id does not match this state")


def _validate_receipt(receipt: Any) -> dict[str, Any]:
    if not isinstance(receipt, dict):
        raise SourceWakeValueError("receipt must be an object")
    unknown = sorted(str(key) for key in receipt if key not in RECEIPT_FIELDS)
    if unknown:
        raise SourceWakeValueError(
            "receipt contains unsupported fields: " + ", ".join(unknown)
        )
    missing = [key for key in IDENTITY_FIELDS if key not in receipt]
    if missing:
        raise SourceWakeValueError(
            "receipt is missing identity fields: " + ", ".join(missing)
        )
    provider = receipt["provider"]
    if not isinstance(provider, str) or provider not in SOURCE_PROVIDERS:
        raise SourceWakeValueError("unsupported source return provider")
    completion_id = receipt["completion_id"]
    if (
        not isinstance(completion_id, str)
        or COMPLETION_ID_PATTERN.fullmatch(completion_id) is None
    ):
        raise SourceWakeValueError("receipt completion_id is not a PetCrew receipt")
    generation = receipt["binding_generation"]
    if not isinstance(generation, str) or not generation:
        raise SourceWakeValueError(
            "receipt binding_generation must be a non-empty opaque string"
        )
    if (
        len(generation) > MAX_IDENTITY_CHARS
        or _has_control_chars(generation)
        or "|" in generation
    ):
        raise SourceWakeValueError(
            "receipt binding_generation must be a bounded token without separators"
        )
    job_id = _require_token(receipt["job_id"], "receipt job_id")
    if "|" in job_id:
        raise SourceWakeValueError(
            "receipt job_id must not contain the identity separator"
        )
    normalized: dict[str, Any] = {
        "provider": provider,
        "completion_id": completion_id,
        "binding_generation": generation,
        "job_id": job_id,
    }
    for key in ("workspace", "session"):
        value = receipt.get(key)
        if value is None:
            continue
        if (
            not isinstance(value, str)
            or len(value) > MAX_METADATA_CHARS
            or _has_control_chars(value)
        ):
            raise SourceWakeValueError(f"receipt {key} must be a bounded string")
        normalized[key] = value
    return normalized


def _validate_archive(value: Any) -> dict[str, str]:
    fields = {"reason", "evidence_sha256", "archived_at", "token_sha256"}
    if not isinstance(value, dict) or set(value) != fields:
        raise SourceWakeValueError("archive metadata has an invalid shape")
    if value["reason"] not in ARCHIVE_REASONS:
        raise SourceWakeValueError("archive reason is not supported")
    for key in ("evidence_sha256", "token_sha256"):
        if not isinstance(value[key], str) or SHA256_PATTERN.fullmatch(value[key]) is None:
            raise SourceWakeValueError(f"{key} must be lower-case SHA256")
    archived_at = value["archived_at"]
    if not isinstance(archived_at, str) or re.fullmatch(
        r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,6})?Z", archived_at
    ) is None:
        raise SourceWakeValueError("archived_at must be an ISO UTC timestamp")
    try:
        from datetime import datetime
        datetime.fromisoformat(archived_at.replace("Z", "+00:00"))
    except ValueError as error:
        raise SourceWakeValueError("archived_at is not a valid timestamp") from error
    return dict(value)


def _identity_text(receipt: dict[str, Any]) -> str:
    return "|".join(str(receipt[key]) for key in IDENTITY_FIELDS)


def _identity_of(receipt: dict[str, Any]) -> tuple[Any, ...]:
    return tuple(receipt[key] for key in IDENTITY_FIELDS)


def _row_sort_key(row: dict[str, Any]) -> tuple[Any, ...]:
    return (
        str(row["provider"]),
        str(row["completion_id"]),
        str(row["binding_generation"]),
        str(row["job_id"]),
    )


def _receipt_view(row: dict[str, Any]) -> dict[str, Any]:
    view = {key: row[key] for key in IDENTITY_FIELDS}
    for key in ("workspace", "session"):
        if key in row:
            view[key] = row[key]
    return view


def _notice_view(notice: dict[str, Any]) -> dict[str, Any]:
    return {
        "notice_id": notice["notice_id"],
        "queue_state": notice["queue_state"],
        "queue_message_id": notice["queue_message_id"],
        "consumed": notice["consumed"],
        "closed": notice["closed"],
        "delivery_observed": notice["delivery_observed"],
        "retryable_no_spawn": notice["retryable_no_spawn"],
        "retry_attempted": notice["retry_attempted"],
        "count": len(notice["receipts"]),
    }


def _unclaimed_manual_notice(notice: dict[str, Any]) -> bool:
    return (
        notice["queue_state"] == "retained_manual"
        and notice["queue_message_id"] is None
        and not notice["delivery_observed"]
        and not notice["consumed"]
        and (not notice["retryable_no_spawn"] or notice["retry_attempted"])
    )


class SourceWakeState:
    """Pure, serializable wake state for exactly one return source."""

    def __init__(self, source_id: str) -> None:
        if not isinstance(source_id, str) or not _is_uuid_token(source_id):
            raise SourceWakeValueError("source_id must be a canonical UUID string")
        self._source_id = source_id
        self._seq = 0
        self._receipts: list[dict[str, Any]] = []
        self._notices: list[dict[str, Any]] = []
        self._terminal_tokens: list[str] = []

    @property
    def source_id(self) -> str:
        return self._source_id

    @classmethod
    def create(cls, source_id: str) -> "SourceWakeState":
        return cls(source_id)

    @classmethod
    def from_dict(cls, data: Any) -> "SourceWakeState":
        if not isinstance(data, dict):
            raise SourceWakeValueError("state payload must be an object")
        if data.get("version") != STATE_VERSION:
            raise SourceWakeValueError("state payload version is not supported")
        state = cls(data.get("source_id"))
        seq = data.get("seq")
        if not isinstance(seq, int) or isinstance(seq, bool) or seq < 0:
            raise SourceWakeValueError("state seq must be an integer")
        state._seq = seq
        state._receipts = cls._load_receipts(data.get("receipts"))
        state._notices = cls._load_notices(data.get("notices"), state._source_id)
        state._terminal_tokens = cls._load_tokens(data.get("terminal_tokens"))
        return state

    @classmethod
    def from_json(cls, raw: Any) -> "SourceWakeState":
        if not isinstance(raw, str):
            raise SourceWakeValueError("state payload must be a JSON string")
        try:
            data = json.loads(raw)
        except ValueError as error:
            raise SourceWakeValueError("state payload is not valid JSON") from error
        return cls.from_dict(data)

    @staticmethod
    def _load_receipts(raw: Any) -> list[dict[str, Any]]:
        if not isinstance(raw, list):
            raise SourceWakeValueError("state receipts must be a list")
        rows: list[dict[str, Any]] = []
        seen: set[tuple[Any, ...]] = set()
        pending = 0
        for item in raw:
            if not isinstance(item, dict):
                raise SourceWakeValueError("state receipt must be an object")
            unknown = sorted(str(key) for key in item if key not in RECEIPT_FIELDS + (
                "seq",
                "state",
                "notice_id",
                "observed_in",
                "noticed",
                "archive",
            ))
            if unknown:
                raise SourceWakeValueError(
                    "state receipt contains unsupported fields: " + ", ".join(unknown)
                )
            base = {key: item[key] for key in RECEIPT_FIELDS if key in item}
            row = _validate_receipt(base)
            row_seq = item.get("seq")
            if not isinstance(row_seq, int) or isinstance(row_seq, bool) or row_seq < 1:
                raise SourceWakeValueError("state receipt seq must be a positive integer")
            state_value = item.get("state")
            if state_value not in RECEIPT_STATES:
                raise SourceWakeValueError("state receipt state is not supported")
            noticed = item.get("noticed")
            if not isinstance(noticed, bool):
                raise SourceWakeValueError("state receipt noticed must be a boolean")
            notice_id = item.get("notice_id")
            if notice_id is not None and not isinstance(notice_id, str):
                raise SourceWakeValueError("state receipt notice_id must be a string")
            observed_in = item.get("observed_in")
            if observed_in is not None and not isinstance(observed_in, str):
                raise SourceWakeValueError("state receipt observed_in must be a string")
            if noticed and not notice_id:
                raise SourceWakeValueError("state receipt noticed without notice_id")
            if not noticed and notice_id:
                raise SourceWakeValueError("state receipt notice_id without noticed")
            archive = item.get("archive")
            if state_value == "archived":
                row["archive"] = _validate_archive(archive)
            elif archive is not None:
                raise SourceWakeValueError("only archived receipts may have archive metadata")
            identity = _identity_of(row)
            if identity in seen:
                raise SourceWakeValueError("state contains duplicate receipt identities")
            seen.add(identity)
            row.update(
                {
                    "seq": row_seq,
                    "state": state_value,
                    "notice_id": notice_id,
                    "observed_in": observed_in,
                    "noticed": noticed,
                }
            )
            rows.append(row)
            if state_value == "pending":
                pending += 1
        if pending > MAX_PENDING_IDENTITIES:
            raise SourceWakeValueError(
                "state payload exceeds the pending identity bound; nothing is evicted"
            )
        return rows

    @staticmethod
    def _load_notices(raw: Any, source_id: str) -> list[dict[str, Any]]:
        if not isinstance(raw, list):
            raise SourceWakeValueError("state notices must be a list")
        notices: list[dict[str, Any]] = []
        seen_ids: set[str] = set()
        open_count = 0
        for item in raw:
            if not isinstance(item, dict):
                raise SourceWakeValueError("state notice must be an object")
            unknown = sorted(str(key) for key in item if key not in NOTICE_FIELDS)
            if unknown:
                raise SourceWakeValueError(
                    "state notice contains unsupported fields: " + ", ".join(unknown)
                )
            required_fields = tuple(key for key in NOTICE_FIELDS
                                    if key not in {"delivery_observed", "retryable_no_spawn",
                                                  "retry_attempted"})
            missing = [key for key in required_fields if key not in item]
            if missing:
                raise SourceWakeValueError(
                    "state notice is missing fields: " + ", ".join(missing)
                )
            notice_id = item["notice_id"]
            if not isinstance(notice_id, str) or not notice_id:
                raise SourceWakeValueError("state notice_id must be a non-empty string")
            if notice_id in seen_ids:
                raise SourceWakeValueError("state contains duplicate notice ids")
            seen_ids.add(notice_id)
            if item["source_id"] != source_id:
                raise SourceWakeValueError("state notice belongs to another source")
            notice_seq = item["seq"]
            if not isinstance(notice_seq, int) or isinstance(notice_seq, bool):
                raise SourceWakeValueError("state notice seq must be an integer")
            receipts = item["receipts"]
            if not isinstance(receipts, list) or any(
                not isinstance(entry, str) for entry in receipts
            ):
                raise SourceWakeValueError("state notice receipts must be strings")
            queue_state = item["queue_state"]
            if queue_state not in NOTICE_QUEUE_STATES:
                raise SourceWakeValueError("state notice queue_state is not supported")
            queue_message_id = item["queue_message_id"]
            if queue_message_id is not None and not _is_uuid_token(queue_message_id):
                raise SourceWakeValueError("state notice queue id is not canonical")
            if not isinstance(item["consumed"], bool) or not isinstance(
                item["closed"], bool
            ):
                raise SourceWakeValueError("state notice flags must be booleans")
            delivery_observed = item.get("delivery_observed", bool(item["closed"]))
            if not isinstance(delivery_observed, bool):
                raise SourceWakeValueError("state notice delivery_observed must be a boolean")
            retryable_no_spawn = item.get("retryable_no_spawn", False)
            retry_attempted = item.get("retry_attempted", False)
            if not isinstance(retryable_no_spawn, bool) or not isinstance(retry_attempted, bool):
                raise SourceWakeValueError("state notice retry flags must be booleans")
            notice = {
                "notice_id": notice_id,
                "source_id": item["source_id"],
                "seq": notice_seq,
                "receipts": list(receipts),
                "queue_state": queue_state,
                "queue_message_id": queue_message_id,
                "consumed": item["consumed"],
                "closed": item["closed"],
                "delivery_observed": delivery_observed,
                "retryable_no_spawn": retryable_no_spawn,
                "retry_attempted": retry_attempted,
            }
            if not notice["closed"] and notice["queue_state"] == "prepared":
                notice["queue_state"] = "uncertain"
            notices.append(notice)
            if not notice["closed"]:
                open_count += 1
        if open_count > 1:
            raise SourceWakeValueError("state contains more than one open notice")
        return notices

    @staticmethod
    def _load_tokens(raw: Any) -> list[str]:
        if not isinstance(raw, list):
            raise SourceWakeValueError("state terminal tokens must be a list")
        if len(raw) > MAX_TERMINAL_TOKENS:
            raise SourceWakeValueError("state contains too many terminal tokens")
        tokens: list[str] = []
        for item in raw:
            if (
                not isinstance(item, str)
                or not item
                or len(item) > MAX_IDENTITY_CHARS
                or _has_control_chars(item)
            ):
                raise SourceWakeValueError("state terminal token is not a bounded token")
            tokens.append(item)
        return tokens

    def to_dict(self) -> dict[str, Any]:
        return {
            "version": STATE_VERSION,
            "source_id": self._source_id,
            "seq": self._seq,
            "receipts": [dict(row) for row in self._receipts],
            "notices": [dict(notice) for notice in self._notices],
            "terminal_tokens": list(self._terminal_tokens),
        }

    def to_json(self, *, indent: int | None = None) -> str:
        return json.dumps(self.to_dict(), ensure_ascii=False, sort_keys=True, indent=indent)

    def _next_seq(self) -> int:
        self._seq += 1
        return self._seq

    def _open_notice(self) -> dict[str, Any] | None:
        for notice in self._notices:
            if not notice["closed"]:
                return notice
        return None

    def _find_notice(self, notice_id: str) -> dict[str, Any] | None:
        for notice in self._notices:
            if notice["notice_id"] == notice_id:
                return notice
        return None

    def _pending_rows(self) -> list[dict[str, Any]]:
        return [row for row in self._receipts if row["state"] == "pending"]

    def _automatic_delta_rows(self) -> list[dict[str, Any]]:
        return sorted(
            (
                row
                for row in self._receipts
                if row["state"] == "pending"
                and not row["noticed"]
                and row["observed_in"] is None
            ),
            key=_row_sort_key,
        )

    def _remember_terminal(self, terminal_token: str) -> None:
        self._terminal_tokens.append(terminal_token)
        if len(self._terminal_tokens) > MAX_TERMINAL_TOKENS:
            del self._terminal_tokens[0]

    def _trim_closed_notices(self) -> None:
        closed = [notice for notice in self._notices if notice["closed"]]
        excess = len(closed) - MAX_CLOSED_NOTICES
        if excess <= 0:
            return
        dropped = {id(notice) for notice in closed[:excess]}
        self._notices = [
            notice for notice in self._notices if id(notice) not in dropped
        ]

    def _create_notice(self, members: list[dict[str, Any]]) -> dict[str, Any]:
        notice = {
            "notice_id": "notice-" + uuid.uuid4().hex,
            "source_id": self._source_id,
            "seq": self._next_seq(),
            "receipts": [_identity_text(row) for row in members],
            "queue_state": "prepared",
            "queue_message_id": None,
            "consumed": False,
            "closed": False,
            "delivery_observed": False,
            "retryable_no_spawn": False,
            "retry_attempted": False,
        }
        self._notices.append(notice)
        for row in members:
            row["noticed"] = True
            row["notice_id"] = notice["notice_id"]
        return {
            "notice_id": notice["notice_id"],
            "source_id": notice["source_id"],
            "queue_state": notice["queue_state"],
            "count": len(members),
            "receipts": [_receipt_view(row) for row in members],
        }

    def intake_receipt(self, source_id: Any, receipt: Any) -> dict[str, Any]:
        _require_source(self._source_id, source_id)
        normalized = _validate_receipt(receipt)
        identity = _identity_text(normalized)
        for existing in self._receipts:
            if (
                existing["provider"],
                existing["completion_id"],
            ) != (normalized["provider"], normalized["completion_id"]):
                continue
            if _identity_of(existing) == _identity_of(normalized):
                return {
                    "accepted": False,
                    "duplicate": True,
                    "overflow": False,
                    "pending_count": len(self._pending_rows()),
                    "receipt": identity,
                }
            raise SourceWakeValueError("inconsistent duplicate identity for completion_id")
        pending_count = len(self._pending_rows())
        if pending_count >= MAX_PENDING_IDENTITIES:
            return {
                "accepted": False,
                "duplicate": False,
                "overflow": True,
                "pending_count": pending_count,
                "receipt": identity,
            }
        row = dict(normalized)
        row.update(
            {
                "seq": self._next_seq(),
                "state": "pending",
                "notice_id": None,
                "observed_in": None,
                "noticed": False,
            }
        )
        self._receipts.append(row)
        return {
            "accepted": True,
            "duplicate": False,
            "overflow": False,
            "pending_count": len(self._pending_rows()),
            "receipt": identity,
        }

    def prepare_notice(self, source_id: Any) -> dict[str, Any] | None:
        _require_source(self._source_id, source_id)
        previous = self._open_notice()
        if previous is not None and not _unclaimed_manual_notice(previous):
            return None
        members = self._automatic_delta_rows()
        if not members:
            return None
        if previous is not None:
            previous["closed"] = True
            self._trim_closed_notices()
        return self._create_notice(members)

    def record_submission(
        self,
        source_id: Any,
        notice_id: Any,
        *,
        outcome: Any,
        queue_message_id: Any = None,
        retryable_no_spawn: Any = False,
    ) -> dict[str, Any]:
        _require_source(self._source_id, source_id)
        if not isinstance(retryable_no_spawn, bool):
            raise SourceWakeValueError("retryable_no_spawn must be a boolean")
        notice_id = _require_token(notice_id, "notice_id")
        notice = self._find_notice(notice_id)
        if notice is None or notice["closed"]:
            raise SourceWakeValueError("an exact open notice_id is required")
        if notice["queue_state"] != "prepared":
            raise SourceWakeValueError("notice already used its single queue attempt")
        reason = "queued"
        queue_state = "uncertain"
        stored_queue_id: str | None = None
        if outcome == "queued":
            if not _is_uuid_token(queue_message_id):
                reason = "malformed queue evidence"
            elif any(
                other["notice_id"] != notice_id
                and other["queue_message_id"] == queue_message_id
                for other in self._notices
            ):
                reason = "foreign queue evidence"
            else:
                queue_state = "queued"
                stored_queue_id = queue_message_id
                reason = "queued"
        elif outcome == "no_spawn":
            queue_state = "retained_manual"
            notice["retryable_no_spawn"] = retryable_no_spawn
            reason = "no spawn proven"
        elif outcome in ("timeout", "malformed", "uncertain"):
            queue_state = "uncertain"
            reason = str(outcome)
        else:
            queue_state = "uncertain"
            reason = "unknown submission outcome"
        notice["queue_state"] = queue_state
        notice["queue_message_id"] = stored_queue_id
        return {
            "notice_id": notice_id,
            "queue_state": queue_state,
            "queue_message_id": stored_queue_id,
            "reason": reason,
        }

    def consume_notice(self, source_id: Any, notice_id: Any) -> dict[str, Any]:
        _require_source(self._source_id, source_id)
        notice_id = _require_token(notice_id, "notice_id")
        notice = self._find_notice(notice_id)
        if notice is None:
            raise SourceWakeValueError("a known notice_id is required")
        if notice["closed"]:
            return {
                "notice_id": notice_id,
                "consumed": notice["consumed"],
                "delivery_observed": notice["delivery_observed"],
                "duplicate": True,
                "status": "already_closed",
            }
        duplicate = notice["consumed"]
        notice["consumed"] = True
        notice["delivery_observed"] = True
        return {
            "notice_id": notice_id,
            "consumed": True,
            "delivery_observed": True,
            "duplicate": duplicate,
            "status": "consumed",
        }

    def close_visible_notice(self, source_id: Any, notice_id: Any, queue_message_id: Any) -> bool:
        """Close one exact finished Desktop slot after a trusted local delivery witness."""
        _require_source(self._source_id, source_id)
        notice = self._open_notice()
        if (notice is None or notice["queue_state"] != "queued"
                or notice["notice_id"] != notice_id or notice["queue_message_id"] != queue_message_id
                or not _is_uuid_token(queue_message_id)):
            return False
        notice["delivery_observed"] = True
        notice["closed"] = True
        self._trim_closed_notices()
        return True

    def list_pending(self, source_id: Any) -> dict[str, Any]:
        _require_source(self._source_id, source_id)
        notice = self._open_notice()
        pending = sorted(self._pending_rows(), key=_row_sort_key)
        if notice is not None and notice["queue_state"] == "queued" and notice["delivery_observed"]:
            manual_ids = {item["notice_id"] for item in self._notices
                          if item["closed"] and _unclaimed_manual_notice(item)}
            pending = [row for row in pending if row["notice_id"] not in manual_ids
                       and row["observed_in"] not in manual_ids]
        if notice is not None and not _unclaimed_manual_notice(notice):
            for row in pending:
                row["observed_in"] = notice["notice_id"]
        return {
            "source_id": self._source_id,
            "notice_id": notice["notice_id"] if notice else None,
            "queue_state": notice["queue_state"] if notice else None,
            "consumed": bool(notice["consumed"]) if notice else False,
            "delivery_observed": bool(notice["delivery_observed"]) if notice else False,
            "count": len(pending),
            "receipts": [_receipt_view(row) for row in pending],
        }

    def acknowledge_receipt(
        self,
        source_id: Any,
        receipt: Any,
        *,
        verified: Any = False,
    ) -> dict[str, Any]:
        if not isinstance(source_id, str) or not _is_uuid_token(source_id):
            raise SourceWakeValueError("source_id must be a canonical UUID string")
        normalized = _validate_receipt(receipt)
        if source_id != self._source_id:
            return {"status": "foreign_source", "acknowledged": False}
        identity = _identity_of(normalized)
        row = next(
            (item for item in self._receipts if _identity_of(item) == identity),
            None,
        )
        if row is None:
            return {"status": "foreign_receipt", "acknowledged": False}
        if row["state"] == "acknowledged":
            return {"status": "duplicate", "acknowledged": True}
        if verified is not True:
            return {"status": "unverified", "acknowledged": False}
        notice = self._open_notice()
        if (
            notice is None
            or not notice["consumed"]
            or row["observed_in"] != notice["notice_id"]
        ):
            return {"status": "unread", "acknowledged": False}
        row["state"] = "acknowledged"
        return {"status": "acknowledged", "acknowledged": True}

    def archive_receipts(
        self,
        source_id: Any,
        items: Any,
        *,
        evidence_sha256: Any,
        token_sha256: Any,
        archived_at: Any,
    ) -> dict[str, Any]:
        """Atomically move an exact, noticed historical batch out of pending."""
        _require_source(self._source_id, source_id)
        if not isinstance(items, list) or not 1 <= len(items) <= 64:
            raise SourceWakeValueError("items must contain 1 to 64 identities")
        if not isinstance(evidence_sha256, str) or SHA256_PATTERN.fullmatch(evidence_sha256) is None:
            raise SourceWakeValueError("evidence_sha256 must be lower-case SHA256")
        if not isinstance(token_sha256, str) or SHA256_PATTERN.fullmatch(token_sha256) is None:
            raise SourceWakeValueError("token_sha256 must be lower-case SHA256")
        if not isinstance(archived_at, str) or re.fullmatch(
            r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,6})?Z", archived_at
        ) is None:
            raise SourceWakeValueError("archived_at must be an ISO UTC timestamp")
        try:
            from datetime import datetime
            datetime.fromisoformat(archived_at.replace("Z", "+00:00"))
        except ValueError as error:
            raise SourceWakeValueError("archived_at is not a valid timestamp") from error

        if self._open_notice() is not None:
            raise SourceWakeValueError("cannot archive while a notice is open")
        normalized: list[tuple[tuple[Any, ...], str]] = []
        seen: set[tuple[Any, ...]] = set()
        for item in items:
            if not isinstance(item, dict) or set(item) != set(IDENTITY_FIELDS + ("reason",)):
                raise SourceWakeValueError("archive item must contain the exact identity and reason fields")
            identity_row = _validate_receipt({key: item[key] for key in IDENTITY_FIELDS})
            reason = item["reason"]
            if reason not in ARCHIVE_REASONS:
                raise SourceWakeValueError("archive reason is not supported")
            identity = _identity_of(identity_row)
            if identity in seen:
                raise SourceWakeValueError("archive batch contains duplicate identities")
            seen.add(identity)
            normalized.append((identity, reason))

        rows = { _identity_of(row): row for row in self._receipts }
        targets = []
        already_archived = 0
        for identity, reason in normalized:
            row = rows.get(identity)
            if row is None:
                raise SourceWakeValueError("archive identity is foreign")
            if row["state"] == "archived":
                metadata = row.get("archive", {})
                if (metadata.get("reason") != reason
                    or metadata.get("evidence_sha256") != evidence_sha256
                    or metadata.get("token_sha256") != token_sha256):
                    raise SourceWakeValueError("archived identity metadata does not match")
                already_archived += 1
                continue
            if row["state"] != "pending":
                raise SourceWakeValueError("only pending identities can be archived")
            if not row["noticed"] or not row["observed_in"]:
                raise SourceWakeValueError("archive identity must be noticed and observed")
            targets.append((row, reason))
        if already_archived and targets:
            raise SourceWakeValueError("archive batch mixes archived and pending identities")
        if already_archived == len(normalized):
            return {"archived": True, "duplicate": True, "count": len(normalized)}
        metadata_time = archived_at
        for row, reason in targets:
            row["state"] = "archived"
            row["archive"] = {
                "reason": reason,
                "evidence_sha256": evidence_sha256,
                "archived_at": metadata_time,
                "token_sha256": token_sha256,
            }
        return {"archived": True, "duplicate": False, "count": len(targets)}

    def source_terminal(self, source_id: Any, terminal_token: Any, *,
                        allow_no_spawn_retry: Any = False) -> dict[str, Any]:
        if not isinstance(allow_no_spawn_retry, bool):
            raise SourceWakeValueError("allow_no_spawn_retry must be a boolean")
        if not isinstance(source_id, str) or not _is_uuid_token(source_id):
            raise SourceWakeValueError("source_id must be a canonical UUID string")
        if source_id != self._source_id:
            return {
                "accepted": False,
                "reason": "foreign_source",
                "closed": False,
                "plan": None,
                "delta_count": 0,
            }
        terminal_token = _require_token(terminal_token, "terminal_token")
        if terminal_token in self._terminal_tokens:
            return {
                "accepted": False,
                "reason": "duplicate_terminal",
                "closed": False,
                "plan": None,
                "delta_count": 0,
            }
        self._remember_terminal(terminal_token)
        notice = self._open_notice()
        if notice is None:
            return {
                "accepted": True,
                "reason": "no open notice",
                "closed": False,
                "plan": None,
                "delta_count": 0,
            }
        if (allow_no_spawn_retry and notice["queue_state"] == "retained_manual"
                and notice["retryable_no_spawn"] and not notice["retry_attempted"]
                and not notice["consumed"]):
            identities = set(notice["receipts"])
            members = [row for row in self._receipts
                       if _identity_text(row) in identities and row["state"] == "pending"]
            if len(members) == len(identities) and members:
                notice["queue_state"] = "prepared"
                notice["retry_attempted"] = True
                return {
                    "accepted": True,
                    "reason": "proven no-spawn retry prepared",
                    "closed": False,
                    "plan": {
                        "notice_id": notice["notice_id"],
                        "source_id": self._source_id,
                        "queue_state": "prepared",
                        "count": len(members),
                        "receipts": [_receipt_view(row) for row in members],
                    },
                    "delta_count": len(members),
                }
        if notice["queue_state"] == "uncertain":
            return {
                "accepted": True,
                "reason": "uncertain notice retained",
                "closed": False,
                "plan": None,
                "delta_count": 0,
            }
        if notice["queue_state"] == "queued" and not notice["delivery_observed"]:
            return {
                "accepted": True,
                "reason": "awaiting_notice_delivery",
                "closed": False,
                "plan": None,
                "delta_count": 0,
            }
        if not notice["consumed"]:
            return {
                "accepted": True,
                "reason": "notice not consumed",
                "closed": False,
                "plan": None,
                "delta_count": 0,
            }
        notice["closed"] = True
        self._trim_closed_notices()
        delta = self._automatic_delta_rows()
        plan = self._create_notice(delta) if delta else None
        return {
            "accepted": True,
            "reason": "notice closed",
            "closed": True,
            "plan": plan,
            "delta_count": len(delta),
        }

    def status(self, source_id: Any) -> dict[str, Any]:
        _require_source(self._source_id, source_id)
        notice = self._open_notice()
        pending_count = len(self._pending_rows())
        return {
            "source_id": self._source_id,
            "pending_count": pending_count,
            "acknowledged_count": sum(
                1 for row in self._receipts if row["state"] == "acknowledged"
            ),
            "overflow": pending_count >= MAX_PENDING_IDENTITIES,
            "notice": _notice_view(notice) if notice else None,
            "closed_notice_count": sum(1 for item in self._notices if item["closed"]),
        }

    def open_manual_pickup(self, source_id: Any) -> dict[str, Any] | None:
        _require_source(self._source_id, source_id)
        pending = sorted(self._pending_rows(), key=_row_sort_key)
        notice = self._open_notice()
        created = False
        if notice is None:
            if not pending:
                return None
            summary = self._create_notice(pending)
            notice = self._find_notice(summary["notice_id"])
            if notice is None:
                raise RuntimeError("created notice missing from source wake state")
            notice["queue_state"] = "retained_manual"
            notice["consumed"] = True
            created = True
        elif notice["queue_state"] != "prepared":
            notice["consumed"] = True
        return {
            "source_id": self._source_id,
            "notice_id": notice["notice_id"],
            "queue_state": notice["queue_state"],
            "queue_message_id": notice["queue_message_id"],
            "consumed": notice["consumed"],
            "delivery_observed": notice["delivery_observed"],
            "retryable_no_spawn": notice["retryable_no_spawn"],
            "retry_attempted": notice["retry_attempted"],
            "count": len(pending),
            "receipts": [_receipt_view(row) for row in pending],
            "created": created,
        }

    def resolve_notice_manual(
        self, source_id: Any, notice_id: Any
    ) -> dict[str, Any]:
        _require_source(self._source_id, source_id)
        notice_id = _require_token(notice_id, "notice_id")
        notice = self._find_notice(notice_id)
        if notice is None:
            raise SourceWakeValueError("known notice_id is required")
        pending_count = len(self._pending_rows())
        if notice["closed"]:
            return {
                "resolved": True,
                "duplicate": True,
                "reason": "already_closed",
                "plan": None,
                "pending_count": pending_count,
            }
        if notice["queue_state"] == "queued" and not notice["delivery_observed"]:
            return {
                "resolved": False,
                "duplicate": False,
                "reason": "awaiting_notice_delivery",
                "plan": None,
                "pending_count": pending_count,
            }
        if not notice["consumed"]:
            return {
                "resolved": False,
                "duplicate": False,
                "reason": "unconsumed",
                "plan": None,
                "pending_count": pending_count,
            }
        if notice["queue_state"] == "prepared":
            return {
                "resolved": False,
                "duplicate": False,
                "reason": "pending_submission",
                "plan": None,
                "pending_count": pending_count,
            }
        if notice["queue_state"] not in ("queued", "uncertain", "retained_manual"):
            raise SourceWakeValueError("notice submission state is not settled")
        notice["closed"] = True
        self._trim_closed_notices()
        return {
            "resolved": True,
            "duplicate": False,
            "reason": "manual_retained",
            "plan": None,
            "pending_count": pending_count,
        }

    def prune_acknowledged(
        self,
        source_id: Any,
        retained_job_ids: Any,
    ) -> dict[str, Any]:
        _require_source(self._source_id, source_id)
        if not isinstance(retained_job_ids, list):
            raise SourceWakeValueError("retained_job_ids must be a list")
        if len(retained_job_ids) > MAX_RETAINED_JOB_IDS:
            raise SourceWakeValueError("retained_job_ids exceeds the identity bound")
        retained: set[str] = set()
        for job_id in retained_job_ids:
            if (
                not isinstance(job_id, str)
                or not job_id
                or len(job_id) > MAX_IDENTITY_CHARS
                or _has_control_chars(job_id)
                or "|" in job_id
            ):
                raise SourceWakeValueError(
                    "retained job_id must be a bounded token without separators"
                )
            if job_id in retained:
                raise SourceWakeValueError("retained_job_ids must be unique")
            retained.add(job_id)
        kept_rows: list[dict[str, Any]] = []
        removed_count = 0
        for row in self._receipts:
            if row["state"] == "acknowledged" and row["job_id"] not in retained:
                removed_count += 1
                continue
            kept_rows.append(row)
        if removed_count:
            self._receipts = kept_rows
        return {"removed_count": removed_count}
