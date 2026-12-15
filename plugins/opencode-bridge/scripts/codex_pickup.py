"""Explicit source-chat pickup; runs only in the existing Relay-owning reader process."""
from __future__ import annotations

import hashlib
import hmac
import json
from pathlib import Path
from typing import Any
import uuid

import codex_relay
import relay_providers
from codex_app_reader import read_thread_delta
from return_journal import FINISHED, RECEIVED, WAITING, production_dispatcher


class CodexPickup:
    def __init__(self, password: str, *, dispatcher=None, reader=None) -> None:
        self._key = hashlib.sha256(("codex-pickup-v1\0" + password).encode("utf-8")).digest()
        self._dispatcher_override = dispatcher
        self._reader = reader or read_thread_delta

    @property
    def dispatcher(self):
        return self._dispatcher_override or production_dispatcher()

    @staticmethod
    def _identity(source: str, workspace: str) -> tuple[str, str]:
        source = codex_relay._canonical_thread_id(source, "source_thread_id")
        if not isinstance(workspace, str) or not Path(workspace).is_absolute() or not Path(workspace).is_dir():
            raise ValueError("existing absolute workspace is required")
        return source, str(Path(workspace).resolve())

    def _record(self, source: str, workspace: str, target: str, completion: str):
        target = codex_relay._canonical_thread_id(target, "target_thread_id")
        if not isinstance(completion, str) or not codex_relay.COMPLETION_ID_PATTERN.fullmatch(completion):
            raise ValueError("valid completion_id is required")
        records = [r for r in self.dispatcher._journal.all_records()
                   if r.provider == "codex" and r.source_task_id == source
                   and r.codex_thread_id == target and r.completion_id == completion
                   and Path(r.workspace).resolve() == Path(workspace).resolve()]
        if len(records) != 1 or not records[0].claimed or not relay_providers.validate(records[0]):
            raise RuntimeError("exact current claimed return is unavailable or stale")
        return records[0]

    @staticmethod
    def _canonical_queue_id(value: Any) -> bool:
        if not isinstance(value, str):
            return False
        try:
            return str(uuid.UUID(value)) == value
        except (ValueError, AttributeError):
            return False

    @classmethod
    def _eligible(cls, record) -> bool:
        # A started or already closed dispatcher run is never a manual pickup.
        if record.turn_started_at or record.turn_id:
            return False
        if record.lifecycle in {RECEIVED, WAITING}:
            return not record.bookkeeping_closed
        # A saved queue/manual pickup already closed its transport bookkeeping
        # but never wrote to the Desktop chat itself, so it still offers one
        # exact read and one explicit acceptance. FAILED/UNCERTAIN stay rejected.
        if record.lifecycle != FINISHED:
            return False
        if record.terminal_evidence == "monitor_pickup_ready":
            return True
        if record.terminal_evidence == "desktop_queue_accepted":
            return (record.delivery_transport == "desktop_queue"
                    and cls._canonical_queue_id(record.queue_message_id))
        return False

    def _wake_read_eligible(self, record) -> bool:
        journal = self.dispatcher._journal._get_journal(record.source_key)
        wake = journal.source_wake
        if wake is None:
            return True
        identity = (record.provider, record.completion_id,
                    record.binding_generation, record.job_id)
        rows = wake.to_dict().get("receipts", [])
        exact = [row for row in rows if (
            row.get("provider"), row.get("completion_id"),
            row.get("binding_generation"), row.get("job_id"),
        ) == identity]
        partial = [row for row in rows if any(
            row.get(key) == value
            for key, value in zip(
                ("provider", "completion_id", "binding_generation", "job_id"), identity
            )
        )]
        if len(exact) > 1 or (not exact and partial):
            raise RuntimeError("source_pickup_integrity_error")
        if not exact:
            # Legacy canonical receipts predate wake enrollment.
            return True
        row = exact[0]
        if row.get("state") == "acknowledged":
            return record.terminal_evidence == "source_pickup_accepted"
        notice = next((item for item in wake.to_dict().get("notices", [])
                       if not item.get("closed")), None)
        return bool(notice and notice.get("consumed")
                    and row.get("observed_in") == notice.get("notice_id"))

    def list_returns(self, source_thread_id: str, workspace: str) -> dict[str, Any]:
        source, workspace = self._identity(source_thread_id, workspace)
        records = self.dispatcher._journal.all_records()
        pending = [dict(target_thread_id=r.codex_thread_id, completion_id=r.completion_id,
                        phase=r.terminal_phase, binding_generation=r.binding_generation,
                        lifecycle=r.lifecycle, error_class=r.error_class)
                   for r in records if r.provider == "codex" and r.source_task_id == source
                   and Path(r.workspace).resolve() == Path(workspace).resolve()
                   and r.claimed and self._eligible(r) and relay_providers.validate(r)]
        return dict(source_thread_id=source, workspace=workspace, returns=pending)

    def _read(self, record, workspace: str) -> tuple[dict[str, Any], str]:
        receipt = codex_relay.return_receipt(record.codex_thread_id, record.source_task_id,
                                             workspace, record.completion_id)
        delta = self._reader(record.codex_thread_id, receipt["anchor"],
                             terminal_agent_id=record.agent_id,
                             terminal_phase=record.terminal_phase)
        if delta.get("matching_terminal_turn") is not True:
            raise RuntimeError("reader did not prove the exact terminal turn")
        # Mutable current thread metadata is not part of the accepted historic answer.
        digest = hashlib.sha256(json.dumps(delta["turns"], ensure_ascii=False,
                                           sort_keys=True, separators=(",", ":")).encode("utf-8")).hexdigest()
        identity = [record.job_id, record.binding_generation, record.source_task_id,
                    record.codex_thread_id, workspace, record.completion_id, record.cursor,
                    record.agent_id, record.terminal_phase, digest]
        token = hmac.new(self._key, json.dumps(identity, separators=(",", ":")).encode("utf-8"),
                         hashlib.sha256).hexdigest()
        return dict(target_thread_id=record.codex_thread_id, source_thread_id=record.source_task_id,
                    completion_id=record.completion_id, phase=receipt["phase"],
                    receipt_state=receipt["receipt_state"], matching_terminal_receipt=True,
                    binding_generation=record.binding_generation, delta=delta), token

    def read_return(self, source_thread_id: str, workspace: str, target_thread_id: str,
                    completion_id: str) -> dict[str, Any]:
        source, workspace = self._identity(source_thread_id, workspace)
        record = self._record(source, workspace, target_thread_id, completion_id)
        result, token = self._read(record, workspace)
        result["acceptance_token"] = (
            token if self._eligible(record) and self._wake_read_eligible(record) else None
        )
        return result

    def accept_return(self, source_thread_id: str, workspace: str, target_thread_id: str,
                      completion_id: str, acceptance_token: str) -> dict[str, Any]:
        source, workspace = self._identity(source_thread_id, workspace)
        if (not isinstance(acceptance_token, str) or len(acceptance_token) != 64
                or any(c not in "0123456789abcdef" for c in acceptance_token)):
            raise ValueError("exact acceptance_token from the read is required")
        dispatcher = self.dispatcher
        lock = dispatcher._journal.get_source_lock(source)
        if not lock.acquire(blocking=False):
            raise RuntimeError("source return is busy; no acceptance was applied")
        try:
            record = self._record(source, workspace, target_thread_id, completion_id)
            already = record.lifecycle == FINISHED and record.terminal_evidence == "source_pickup_accepted"
            if not already and not self._eligible(record):
                raise RuntimeError("return is not eligible for explicit acceptance")
            _result, initial_expected = self._read(record, workspace)
            if not hmac.compare_digest(acceptance_token, initial_expected):
                raise ValueError("acceptance token does not match this exact return delta")
            def validate_current(current) -> bool:
                if current is not record or not relay_providers.validate(current):
                    return False
                if not already and not self._eligible(current):
                    return False
                if not self._wake_read_eligible(current):
                    return False
                _result, expected = self._read(current, workspace)
                return hmac.compare_digest(acceptance_token, expected)

            result = dispatcher._journal.accept_pickup_receipt(
                source, record.job_id,
                binding_lock=lambda current: codex_relay._binding_lock_for_opaque(
                    current.session_id
                ),
                validate=validate_current,
            )
            # This provider bookkeeping follows the durable canonical+wake WAL.
            # Recovery may safely repeat this idempotent bookkeeping, never a turn.
            if relay_providers.complete(record):
                dispatcher._journal.mark_bookkeeping(record.job_id, closed=True)
            else:
                raise RuntimeError("provider delivery remains pending reconciliation")
            dispatcher.publish_pending()
            return dict(accepted=True, completion_id=completion_id,
                        already_accepted=result["already_accepted"],
                        card_updated=result["card_updated"])
        finally:
            lock.release()
