"""Exact, explicit pickup of one claimed OpenCode completion receipt."""
from __future__ import annotations

import hashlib
import hmac
import json
from pathlib import Path
import re
from typing import Any, Callable

import relay_providers
from return_journal import FINISHED


_DOMAIN = "opencode-pickup-v1\0"
_COMPLETION = re.compile(r"^completion:[0-9a-f]{64}$")
_TOKEN = re.compile(r"^[0-9a-f]{64}$")


class OpenCodePickup:
    """Optional adapter over the existing journal/provider/read dependencies."""

    def __init__(
        self,
        password: str,
        *,
        dispatcher: Any,
        reader: Callable[..., dict[str, Any]] | None = None,
    ) -> None:
        if not isinstance(password, str) or not password:
            raise ValueError("reader password is required")
        if dispatcher is None:
            raise ValueError("shared dispatcher is required")
        self._key = hashlib.sha256((_DOMAIN + password).encode("utf-8")).digest()
        self._dispatcher = dispatcher
        self._reader = reader

    @staticmethod
    def _source_id(value: Any) -> str:
        import codex_relay

        return codex_relay._canonical_thread_id(value, "source_thread_id")

    @staticmethod
    def _workspace(value: Any) -> str:
        if not isinstance(value, str) or not Path(value).is_absolute():
            raise ValueError("existing absolute workspace is required")
        path = Path(value).resolve(strict=True)
        if not path.is_dir():
            raise ValueError("existing absolute workspace is required")
        return str(path)

    @staticmethod
    def _session(value: Any) -> str:
        if not isinstance(value, str) or not value.startswith("ses") or len(value) > 200:
            raise ValueError("valid OpenCode session_id is required")
        return value

    @staticmethod
    def _completion(value: Any) -> str:
        if not isinstance(value, str) or _COMPLETION.fullmatch(value) is None:
            raise ValueError("valid completion_id is required")
        return value

    def _reader_fn(self):
        if self._reader is not None:
            return self._reader
        from opencode_bridge import read_exact_completion

        return read_exact_completion

    def _record(self, source: str, workspace: str, session_id: str, completion: str):
        # Relay exposes the opaque session ID; direct OpenCode callers retain the native ID.
        records = [record for record in self._dispatcher._journal.all_records()
                   if record.provider == "opencode"
                   and record.source_task_id == source
                   and session_id in (record.session_id, record.opencode_session_id)
                   and record.completion_id == completion
                   and Path(record.workspace).resolve() == Path(workspace).resolve()]
        if (len(records) != 1 or not records[0].claimed
                or not relay_providers.validate(records[0])):
            raise RuntimeError("exact current claimed OpenCode return is unavailable or stale")
        return records[0]

    @staticmethod
    def _identity(record: Any, workspace: str, message_id: str, digest: str) -> list[Any]:
        return [record.job_id, record.binding_generation, record.source_task_id,
                workspace, record.session_id, record.opencode_session_id,
                record.completion_id, record.cursor, record.terminal_phase, message_id, digest]

    def _wake_read_eligible(self, record: Any) -> bool:
        source = self._dispatcher._journal._get_journal(record.source_key)
        wake = source.source_wake
        if wake is None:
            return True
        identity = (record.provider, record.completion_id,
                    record.binding_generation, record.job_id)
        rows = wake.to_dict().get("receipts", [])
        exact = [row for row in rows if (
            row.get("provider"), row.get("completion_id"),
            row.get("binding_generation"), row.get("job_id"),
        ) == identity]
        partial = [row for row in rows if (
            row.get("job_id") == record.job_id
            or (row.get("provider"), row.get("completion_id"),
                row.get("binding_generation")) == identity[:3]
        )]
        if len(exact) > 1 or (not exact and partial):
            raise RuntimeError("source_pickup_integrity_error")
        if not exact:
            return True
        row = exact[0]
        if row.get("state") == "acknowledged":
            return record.terminal_evidence == "source_pickup_accepted"
        notice = next((item for item in wake.to_dict().get("notices", [])
                       if not item.get("closed")), None)
        return bool(notice and notice.get("consumed")
                    and row.get("observed_in") == notice.get("notice_id"))

    def _read_record(self, record: Any, workspace: str) -> tuple[dict[str, Any], str | None]:
        phase = record.terminal_phase
        if phase in {"failed", "cancelled"}:
            return ({
                "source_thread_id": record.source_task_id,
                "workspace": workspace,
                "session_id": record.opencode_session_id,
                "completion_id": record.completion_id,
                "phase": phase,
                "receipt_state": phase,
                "diagnostic": {
                    "error_class": record.error_class or "terminal_not_completed",
                    "terminal_evidence": record.terminal_evidence,
                    "exit_code": record.exit_code,
                },
                "assistant_message": None,
                "acceptance_token": None,
            }, None)
        if phase != "completed":
            raise RuntimeError("exact OpenCode receipt phase is unsupported")
        result = self._reader_fn()(
            workspace, record.opencode_session_id, record.completion_id, phase="completed"
        )
        message = result.get("assistant_message")
        if (not isinstance(message, dict) or message.get("role") != "assistant"
                or not isinstance(message.get("id"), str)
                or not message["id"] or not isinstance(message.get("text"), str)):
            raise RuntimeError("exact OpenCode reader did not return one sanitized assistant message")
        digest = hashlib.sha256(json.dumps(
            message, ensure_ascii=False, sort_keys=True, separators=(",", ":")
        ).encode("utf-8")).hexdigest()
        identity = self._identity(record, workspace, message["id"], digest)
        token = hmac.new(self._key, json.dumps(
            identity, ensure_ascii=False, separators=(",", ":")
        ).encode("utf-8"), hashlib.sha256).hexdigest()
        return ({
            "source_thread_id": record.source_task_id,
            "workspace": workspace,
            "session_id": record.opencode_session_id,
            "completion_id": record.completion_id,
            "phase": phase,
            "receipt_state": "completed",
            "assistant_message": dict(message),
            "acceptance_token": token,
        }, token)

    def read_return(self, source_thread_id: str, workspace: str, session_id: str,
                    completion_id: str) -> dict[str, Any]:
        source = self._source_id(source_thread_id)
        workspace = self._workspace(workspace)
        session_id = self._session(session_id)
        completion_id = self._completion(completion_id)
        record = self._record(source, workspace, session_id, completion_id)
        result, token = self._read_record(record, workspace)
        if (token is not None and (record.lifecycle != FINISHED
                or record.turn_started_at or record.turn_id
                or record.terminal_evidence not in {"monitor_pickup_ready", "desktop_queue_accepted"}
                or not self._wake_read_eligible(record))):
            result["acceptance_token"] = None
        return result

    def accept_return(self, source_thread_id: str, workspace: str, session_id: str,
                      completion_id: str, acceptance_token: str) -> dict[str, Any]:
        source = self._source_id(source_thread_id)
        workspace = self._workspace(workspace)
        session_id = self._session(session_id)
        completion_id = self._completion(completion_id)
        if not isinstance(acceptance_token, str) or _TOKEN.fullmatch(acceptance_token) is None:
            raise ValueError("exact acceptance_token from the read is required")
        record = self._record(source, workspace, session_id, completion_id)
        if (record.lifecycle != FINISHED or record.turn_started_at or record.turn_id
                or record.terminal_evidence not in {"monitor_pickup_ready", "desktop_queue_accepted", "source_pickup_accepted"}):
            raise RuntimeError("OpenCode return is not eligible for explicit acceptance")

        def validate_current(current: Any) -> bool:
            if current is not record or not relay_providers.validate(current):
                return False
            result, token = self._read_record(current, workspace)
            return (token is not None and result.get("receipt_state") == "completed"
                    and hmac.compare_digest(acceptance_token, token))

        result = self._dispatcher._journal.accept_pickup_receipt(
            source, record.job_id,
            binding_lock=lambda _current: relay_providers._OPENCODE_LOCK,
            validate=validate_current,
        )
        if relay_providers.complete(record):
            self._dispatcher._journal.mark_bookkeeping(record.job_id, closed=True)
        else:
            raise RuntimeError("provider delivery remains pending reconciliation")
        self._dispatcher.publish_pending()
        return {
            "accepted": True,
            "completion_id": completion_id,
            "already_accepted": result["already_accepted"],
            "card_updated": result["card_updated"],
        }
