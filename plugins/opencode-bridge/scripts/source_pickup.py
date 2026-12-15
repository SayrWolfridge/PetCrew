"""Source-wide metadata pickup and signed manual-notice resolution.

This adapter owns no journal, provider, listener, profile, or configuration.
Callers inject the existing authenticated journal and provider validator.
Only sanitized identities and canonical return metadata leave this module.
"""

from __future__ import annotations

import hashlib
import hmac
import json
import re
import uuid
from datetime import datetime, timezone, timedelta
from typing import Any, Callable

from notice_continuation import continuation_guard


_TOKEN_RE = re.compile(r"^[0-9a-f]{64}$")
_IDENTITY_KEYS = ("provider", "completion_id", "binding_generation", "job_id")
_RESOLUTION_DOMAIN = "relay-notice-resolution-v1\0"


class SourcePickup:
    """Injected metadata-only source pickup adapter for one existing journal."""

    def __init__(
        self,
        password: str,
        *,
        journal: Any,
        providers: Any,
        on_manual_resolution: Callable[[str], Any] | None = None,
    ) -> None:
        if not isinstance(password, str) or not password:
            raise ValueError("reader password is required")
        if journal is None or providers is None:
            raise ValueError("journal and providers are required")
        self._key = hashlib.sha256(
            (_RESOLUTION_DOMAIN + password).encode("utf-8")
        ).digest()
        self._journal = journal
        self._providers = providers
        self._on_manual_resolution = on_manual_resolution

    @staticmethod
    def _source_id(value: Any) -> str:
        if not isinstance(value, str):
            raise ValueError("source_thread_id must be a canonical UUID")
        try:
            parsed = uuid.UUID(value)
        except (TypeError, ValueError, AttributeError) as error:
            raise ValueError("source_thread_id must be a canonical UUID") from error
        if str(parsed) != value:
            raise ValueError("source_thread_id must be a canonical UUID")
        return value

    @staticmethod
    def _identity(row: dict[str, Any]) -> tuple[str, str, str, str]:
        return tuple(row[key] for key in _IDENTITY_KEYS)  # type: ignore[return-value]

    @classmethod
    def _identity_text(cls, row: dict[str, Any]) -> str:
        return "|".join(cls._identity(row))

    @staticmethod
    def _record_identity(record: Any) -> tuple[str, str, str, str]:
        return (
            record.provider,
            record.completion_id,
            record.binding_generation,
            record.job_id,
        )

    def _canonical_records(self, source_id: str) -> list[Any]:
        source_key = hashlib.sha256(source_id.encode("utf-8")).hexdigest()
        with self._journal._lock:
            source = self._journal._get_journal(source_key)
            return [record for record in source.records
                    if record.source_task_id == source_id]

    def _matching_records(
        self, source_id: str, wake: dict[str, Any]
    ) -> tuple[list[Any], dict[tuple[str, str, str, str], Any]]:
        records = self._canonical_records(source_id)
        by_identity: dict[tuple[str, str, str, str], list[Any]] = {}
        for record in records:
            by_identity.setdefault(self._record_identity(record), []).append(record)
        result: dict[tuple[str, str, str, str], Any] = {}
        for row in wake["receipts"]:
            identity = self._identity(row)
            found = by_identity.get(identity, [])
            if len(found) != 1 or found[0].job_id != row["job_id"]:
                raise RuntimeError("source_pickup_integrity_error")
            result[identity] = found[0]
        return records, result

    def _record_view(self, record: Any, row: dict[str, Any]) -> dict[str, Any]:
        try:
            current = self._providers.validate(record) is True
        except Exception:
            current = False
        if not record.claimed:
            reason = "source_not_claimed"
        elif record.lifecycle == "uncertain":
            reason = "canonical_uncertain_manual"
        elif not current:
            reason = "current_binding_unavailable"
        elif record.lifecycle != "finished":
            reason = "canonical_not_finished"
        else:
            reason = None
        return {
            **{key: row[key] for key in _IDENTITY_KEYS},
            "source_thread_id": record.source_task_id,
            "workspace": record.workspace,
            "target_thread_id": record.codex_thread_id,
            "session_id": record.session_id,
            "cursor": record.cursor,
            "phase": record.terminal_phase,
            "lifecycle": record.lifecycle,
            "claimed": bool(record.claimed),
            "read_eligible": bool(record.claimed and current and record.lifecycle == "finished"),
            "manual_reason": reason,
        }

    @staticmethod
    def _notice(wake: dict[str, Any], notice_id: str) -> dict[str, Any] | None:
        return next((notice for notice in wake["notices"]
                     if notice["notice_id"] == notice_id), None)

    def _snapshot(
        self,
        source_id: str,
        wake: dict[str, Any],
        notice: dict[str, Any],
        canonical_records: list[Any],
        records_by_identity: dict[tuple[str, str, str, str], Any],
    ) -> dict[str, Any]:
        member_texts = sorted(set(notice["receipts"]))
        identities = {tuple(text.split("|", 3)) for text in member_texts}
        for row in wake["receipts"]:
            if row["observed_in"] == notice["notice_id"]:
                identities.add(self._identity(row))
        rows_by_identity = {self._identity(row): row for row in wake["receipts"]}
        canonical_by_identity: dict[tuple[str, str, str, str], list[Any]] = {}
        for canonical in canonical_records:
            canonical_by_identity.setdefault(self._record_identity(canonical), []).append(canonical)
        observed = []
        for identity in sorted(identities):
            row = rows_by_identity.get(identity)
            record = records_by_identity.get(identity)
            canonical_matches = canonical_by_identity.get(identity, [])
            if len(canonical_matches) > 1:
                raise RuntimeError("source_pickup_integrity_error")
            if record is None and canonical_matches:
                raise RuntimeError("source_pickup_integrity_error")
            if row is None and record is None:
                observed.append({
                    **dict(zip(_IDENTITY_KEYS, identity)),
                    "state": "retention_absent",
                })
                continue
            if row is None or record is None:
                raise RuntimeError("source_pickup_integrity_error")
            observed.append({
                **{key: row[key] for key in _IDENTITY_KEYS},
                "state": row["state"],
                "noticed": row["noticed"],
                "observed_in": row["observed_in"],
                "canonical_claimed": bool(record.claimed),
                "canonical_lifecycle": record.lifecycle,
                "canonical_workspace": record.workspace,
                "canonical_target_thread_id": record.codex_thread_id,
                "canonical_session_id": record.session_id,
                "canonical_cursor": record.cursor,
                "canonical_phase": record.terminal_phase,
            })
        return {
            "version": 1,
            "source_thread_id": source_id,
            "notice_id": notice["notice_id"],
            "notice_seq": notice["seq"],
            "queue_state": notice["queue_state"],
            "queue_message_id": notice["queue_message_id"],
            "consumed": notice["consumed"],
            "delivery_observed": notice["delivery_observed"],
            "resolution": "retain_pending_manual",
            "members": member_texts,
            "observed_receipts": observed,
        }

    def _sign(self, snapshot: dict[str, Any]) -> str:
        payload = json.dumps(
            snapshot, ensure_ascii=False, sort_keys=True, separators=(",", ":")
        ).encode("utf-8")
        return hmac.new(self._key, payload, hashlib.sha256).hexdigest()

    @classmethod
    def _archive_arguments(cls, source_thread_id, items, evidence_sha256):
        source = cls._source_id(source_thread_id)
        if not isinstance(evidence_sha256, str) or _TOKEN_RE.fullmatch(evidence_sha256) is None:
            raise ValueError("evidence_sha256 must be 64 lowercase hexadecimal characters")
        if not isinstance(items, list) or not 1 <= len(items) <= 64:
            raise ValueError("archive items must contain 1 to 64 exact identities")
        normalized, seen = [], set()
        for item in items:
            if not isinstance(item, dict) or set(item) != set(_IDENTITY_KEYS) | {"reason"}:
                raise ValueError("invalid archive item fields")
            if not isinstance(item["provider"], str) or item["provider"] not in {"codex", "opencode"}:
                raise ValueError("invalid archive provider")
            if not isinstance(item["completion_id"], str) or re.fullmatch(r"completion:[0-9a-f]{64}", item["completion_id"]) is None:
                raise ValueError("invalid archive completion")
            for key in ("job_id", "binding_generation"):
                value = item[key]
                if not isinstance(value, str) or not 1 <= len(value) <= 200 or "|" in value or any(ord(c) < 32 or ord(c) == 127 for c in value):
                    raise ValueError("invalid archive identity")
            if not isinstance(item["reason"], str) or item["reason"] not in {"historical_failed", "historical_empty"}:
                raise ValueError("invalid archive reason")
            identity = cls._identity(item)
            if identity in seen:
                raise ValueError("duplicate archive identity")
            seen.add(identity)
            normalized.append(dict(item))
        return source, sorted(normalized, key=cls._identity)

    def _archive_snapshot(self, source, items, evidence_sha256):
        wake = self._journal.source_wake_snapshot(source)
        if wake is None:
            raise RuntimeError("source_wake_absent")
        _, records = self._matching_records(source, wake)
        if any(not notice["closed"] for notice in wake["notices"]):
            raise RuntimeError("archive_notice_open")
        rows = {self._identity(row): row for row in wake["receipts"]}
        chosen = []
        for item in items:
            identity = self._identity(item)
            row, record = rows.get(identity), records.get(identity)
            if row is None or record is None:
                raise RuntimeError("archive_identity_missing")
            if row["state"] != "pending" or not row["noticed"] or not row["observed_in"]:
                raise RuntimeError("archive_unreviewed_or_not_pending")
            if record.lifecycle not in {"finished", "failed"} or not record.claimed or not record.bookkeeping_closed:
                raise RuntimeError("archive_canonical_ineligible")
            phase_ok = (record.terminal_phase in {"failed", "cancelled"} if item["reason"] == "historical_failed" else record.terminal_phase == "completed")
            if not phase_ok or record.terminal_evidence == "source_pickup_accepted":
                raise RuntimeError("archive_outcome_mismatch")
            try:
                created = datetime.fromisoformat(record.created_at.replace("Z", "+00:00"))
                if created.tzinfo is None or created > datetime.now(timezone.utc) - timedelta(hours=24):
                    raise ValueError("recent")
            except (TypeError, ValueError, AttributeError):
                raise RuntimeError("archive_recent_or_invalid_time") from None
            chosen.append(record.to_dict())
        return {"domain": "historical-archive-v1", "source_thread_id": source,
                "items": items, "evidence_sha256": evidence_sha256,
                "wake": wake, "canonical_records": chosen}

    def prepare_archive(self, source_thread_id, items, evidence_sha256):
        source, items = self._archive_arguments(source_thread_id, items, evidence_sha256)
        with self._journal.get_source_lock(source), self._journal._lock:
            snapshot = self._archive_snapshot(source, items, evidence_sha256)
            return {"source_thread_id": source, "items": items,
                    "evidence_sha256": evidence_sha256, "count": len(items),
                    "archive_token": self._sign(snapshot)}

    def archive_returns(self, source_thread_id, items, evidence_sha256, archive_token):
        source, items = self._archive_arguments(source_thread_id, items, evidence_sha256)
        if not isinstance(archive_token, str) or _TOKEN_RE.fullmatch(archive_token) is None:
            raise ValueError("archive_token must be 64 lowercase hexadecimal characters")
        token_hash = hashlib.sha256(archive_token.encode("ascii")).hexdigest()
        with self._journal.get_source_lock(source), self._journal._lock:
            wake = self._journal.source_wake_snapshot(source)
            if wake is None:
                raise RuntimeError("source_wake_absent")
            rows = {self._identity(row): row for row in wake["receipts"]}
            if all(rows.get(self._identity(item), {}).get("state") == "archived" for item in items):
                original_batch = {self._identity(row) for row in wake["receipts"]
                                  if row["state"] == "archived"
                                  and row["archive"]["token_sha256"] == token_hash}
                if original_batch != {self._identity(item) for item in items}:
                    raise RuntimeError("archive_replay_mismatch")
                for item in items:
                    meta = rows[self._identity(item)]["archive"]
                    if meta["reason"] != item["reason"] or meta["evidence_sha256"] != evidence_sha256 or not hmac.compare_digest(meta["token_sha256"], token_hash):
                        raise RuntimeError("archive_replay_mismatch")
                return {"source_thread_id": source, "archived": True, "duplicate": True, "count": len(items)}
            snapshot = self._archive_snapshot(source, items, evidence_sha256)
            if not hmac.compare_digest(archive_token, self._sign(snapshot)):
                raise RuntimeError("stale_archive_token")
            result = self._journal.update_source_wake(
                source, "archive_receipts", items, evidence_sha256=evidence_sha256,
                token_sha256=token_hash, archived_at=datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"))
            return {"source_thread_id": source, **result}

    def list_archived(self, source_thread_id):
        source = self._source_id(source_thread_id)
        with self._journal.get_source_lock(source), self._journal._lock:
            wake = self._journal.source_wake_snapshot(source)
            if wake is None:
                return {"source_thread_id": source, "archived": []}
            _, records = self._matching_records(source, wake)
            result = []
            for row in sorted(wake["receipts"], key=self._identity):
                if row["state"] != "archived": continue
                record = records[self._identity(row)]
                result.append({**{key: row[key] for key in _IDENTITY_KEYS},
                    "phase": record.terminal_phase, "lifecycle": record.lifecycle,
                    "error_class": record.error_class, "terminal_evidence": record.terminal_evidence,
                    "archive": {key: value for key, value in row["archive"].items() if key != "token_sha256"}})
            return {"source_thread_id": source, "archived": result}

    def list_returns(self, source_thread_id: str) -> dict[str, Any]:
        source_id = self._source_id(source_thread_id)
        with self._journal.get_source_lock(source_id):
            wake = self._journal.source_wake_snapshot(source_id)
            if wake is None:
                return {"source_thread_id": source_id, "notice": None, "returns": [],
                        "continuation": continuation_guard()}
            records, by_identity = self._matching_records(source_id, wake)
            metadata = self._journal.update_source_wake(source_id, "list_pending")
            updated = self._journal.source_wake_snapshot(source_id)
            if updated is None:
                raise RuntimeError("source_pickup_integrity_error")
            returns = [self._record_view(by_identity[self._identity(row)], row)
                       for row in sorted(metadata["receipts"], key=self._identity)]
            open_notice = next((item for item in updated["notices"] if not item["closed"]), None)
            result: dict[str, Any] = {
                "source_thread_id": source_id,
                "notice": {
                    "notice_id": metadata["notice_id"],
                    "queue_state": metadata["queue_state"],
                    "consumed": metadata["consumed"],
                    "delivery_observed": metadata["delivery_observed"],
                } if metadata["notice_id"] else None,
                "returns": returns,
                "continuation": continuation_guard(),
            }
            if open_notice is not None and open_notice["consumed"]:
                snap = self._snapshot(source_id, updated, open_notice, records, by_identity)
                result["resolution_snapshot"] = snap
                result["resolution_token"] = self._sign(snap)
            return result

    def consume_notice(self, source_thread_id: str, notice_id: str) -> dict[str, Any]:
        source_id = self._source_id(source_thread_id)
        if not isinstance(notice_id, str) or not notice_id:
            raise ValueError("notice_id is required")
        with self._journal.get_source_lock(source_id):
            wake = self._journal.source_wake_snapshot(source_id)
            if wake is None:
                raise RuntimeError("source_wake_absent")
            self._matching_records(source_id, wake)
            result = self._journal.update_source_wake(
                source_id, "consume_notice", notice_id
            )
            guard = continuation_guard()
            guard["instruction"] = (
                "Process quietly. Call relay_list_returns for the same source_thread_id. "
                "Read each listed exact provider receipt once, using its source, session "
                "and completion IDs. "
                "Reconcile with the authorized outcome and current artifacts before accepting "
                "that exact read token. Keep unread or unavailable receipts for manual reconciliation. "
                "For a delivered notice, re-list after reconciliation and use the fresh "
                "resolution_token with relay_resolve_notice for that exact notice. "
                "Report only a verified user-plan milestone, a changed project blocker, "
                "or a decision requiring Owner. " + guard["instruction"]
            )
            return {**result, "continuation": guard}

    def open_manual_pickup(self, source_thread_id: str) -> dict[str, Any] | None:
        source_id = self._source_id(source_thread_id)
        with self._journal.get_source_lock(source_id):
            wake = self._journal.source_wake_snapshot(source_id)
            if wake is None:
                return None
            self._matching_records(source_id, wake)
            opened = self._journal.update_source_wake(
                source_id, "open_manual_pickup", create=False
            )
            if opened is None:
                return None
            refreshed = self._journal.source_wake_snapshot(source_id)
            if refreshed is None:
                raise RuntimeError("source_pickup_integrity_error")
            _records, by_identity = self._matching_records(source_id, refreshed)
            rows = [row for row in refreshed["receipts"] if row["state"] == "pending"]
            rows.sort(key=self._identity)
            return {
                "source_thread_id": source_id,
                "notice_id": opened["notice_id"],
                "queue_state": opened["queue_state"],
                "queue_message_id": opened["queue_message_id"],
                "consumed": opened["consumed"],
                "delivery_observed": opened["delivery_observed"],
                "count": len(rows),
                "returns": [self._record_view(by_identity[self._identity(row)], row)
                            for row in rows],
                "created": opened["created"],
            }

    def resolve_notice(
        self,
        source_thread_id: str,
        notice_id: str,
        resolution_token: str,
    ) -> dict[str, Any]:
        source_id = self._source_id(source_thread_id)
        if not isinstance(notice_id, str) or not notice_id:
            return {"resolved": False, "duplicate": False, "reason": "invalid_notice"}
        if not isinstance(resolution_token, str) or _TOKEN_RE.fullmatch(resolution_token) is None:
            return {"resolved": False, "duplicate": False, "reason": "invalid_resolution_token"}
        with self._journal.get_source_lock(source_id):
            # Canonical transitions take the journal lock directly, so pin the
            # reconstructed snapshot through the CAS and atomic wake close.
            # Lock order is source -> journal; callbacks run after journal unlock.
            with self._journal._lock:
                wake = self._journal.source_wake_snapshot(source_id)
                if wake is None:
                    return {"resolved": False, "duplicate": False, "reason": "notice_missing"}
                records, by_identity = self._matching_records(source_id, wake)
                notice = self._notice(wake, notice_id)
                if notice is None:
                    return {"resolved": False, "duplicate": False, "reason": "notice_missing"}
                if not notice["consumed"]:
                    return {"resolved": False, "duplicate": False, "reason": "unconsumed"}
                snapshot = self._snapshot(source_id, wake, notice, records, by_identity)
                if not hmac.compare_digest(resolution_token, self._sign(snapshot)):
                    return {"resolved": False, "duplicate": False, "reason": "stale_resolution"}
                closed = self._journal.update_source_wake(
                    source_id, "resolve_notice_manual", notice_id
                )
                if closed["duplicate"]:
                    return {
                        "resolved": True,
                        "duplicate": True,
                        "reason": "already_closed",
                        "resolved_notice_id": notice_id,
                        "remaining_manual_count": closed["pending_count"],
                        "fresh_delta_count": 0,
                        "new_notice_id": None,
                    }
                response = {
                    "resolved": bool(closed["resolved"]),
                    "duplicate": False,
                    "reason": closed["reason"],
                    "resolved_notice_id": notice_id if closed["resolved"] else None,
                    "remaining_manual_count": closed["pending_count"],
                    "fresh_delta_count": 0,
                    "new_notice_id": None,
                    "callback_error": False,
                }
            if not closed["resolved"] or self._on_manual_resolution is None:
                return response
            try:
                callback_result = self._on_manual_resolution(source_id)
                if isinstance(callback_result, dict):
                    count = callback_result.get("fresh_delta_count", 0)
                    new_notice = callback_result.get("notice_id")
                    if isinstance(count, int) and not isinstance(count, bool) and count >= 0:
                        response["fresh_delta_count"] = count
                    if isinstance(new_notice, str):
                        response["new_notice_id"] = new_notice
            except Exception:
                response["callback_error"] = True
            return response
