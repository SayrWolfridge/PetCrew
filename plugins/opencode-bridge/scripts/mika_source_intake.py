"""Explicitly injected, caller-driven Mika intake; transport deadlines are admitted by caller."""

from __future__ import annotations

from typing import Any

from mika_mirror import (
    EVENT_KEYS, KIND_STAGE, KIND_TECHNICAL, MAX_ID, STATES,
    STATE_PENDING, STATE_OFFLINE, MirrorEngine,
)

REASONS = frozenset({
    "", "invalid_event", "unknown_keys", "intake_disabled", "intake_unavailable",
    "absent_route", "ambiguous_mapping", "duplicate_mapping", "foreign_project",
    "unmapped_session", "unknown_card", "source_unavailable", "stale",
    "unsupported_card_type", "unsupported_stage", *STATES,
})
STATUSES = frozenset({"accepted", "duplicate", "rejected", "stale", "unsupported", "unavailable"})
MAX_KEY = 4 * MAX_ID + 64


def _identifier(value: Any) -> bool:
    return (isinstance(value, str) and 0 < len(value) <= MAX_ID
            and value == value.strip()
            and all(c.isalnum() or c in "-_.:/@+" for c in value))


def _receipt(status: str, reason: str = "", key: str = "", state: str = "") -> dict[str, str]:
    return {"status": status, "reason": reason, "dedupe_key": key, "state": state}


class MikaSourceIntake:
    """Wrap a reviewed engine. Caller explicitly admits mapping and callback deadlines.

    Construction creates no state or worker. The injected engine owns SQLite and all
    source/sink behaviour. Production callback deadlines are a caller precondition.
    """

    def __init__(self, engine: MirrorEngine | None = None, *, enabled: bool = False,
                 callbacks_deadline_guaranteed: bool = False) -> None:
        self._engine = engine
        self.enabled = (enabled is True and callbacks_deadline_guaranteed is True
                        and isinstance(engine, MirrorEngine))

    def accept(self, event: Any) -> dict[str, str]:
        if not self.enabled:
            return _receipt("unavailable", "intake_disabled")
        if not isinstance(event, dict):
            return _receipt("rejected", "invalid_event")
        if any(key not in EVENT_KEYS for key in event):
            return _receipt("rejected", "unknown_keys")
        if any(not _identifier(value) for value in event.values()):
            return _receipt("rejected", "invalid_event")
        kind = event.get("kind")
        required = {"kind", "card_id", "project"}
        if kind == KIND_STAGE:
            required.add("source_revision")
        elif kind == KIND_TECHNICAL:
            required.update({"binding_generation", "completion_id", "phase"})
        else:
            return _receipt("rejected", "invalid_event")
        if not required.issubset(event):
            return _receipt("rejected", "invalid_event")
        try:
            result = self._engine.accept(dict(event))
            status = result.get("status")
            if status not in STATUSES:
                return _receipt("unavailable", "intake_unavailable")
            reason = "stale" if status == "stale" else result.get("reason", "")
            if reason not in REASONS:
                reason = "intake_unavailable"
            state = result.get("state", "")
            if state not in STATES:
                state = ""
            key = result.get("dedupe_key", "")
            if (not isinstance(key, str) or len(key) > MAX_KEY
                    or any(not (c.isalnum() or c in "-_.:/@+") for c in key)):
                key = ""
            return _receipt(status, reason, key, state)
        except Exception:
            return _receipt("unavailable", "intake_unavailable")

    def after_response(self, receipt: dict[str, str]) -> None:
        """One existing-engine batch after durable HTTP acknowledgement; errors stay local."""
        if (not self.enabled or receipt.get("status") not in {"accepted", "duplicate"}
                or receipt.get("state") not in {STATE_PENDING, STATE_OFFLINE}):
            return
        key = receipt.get("dedupe_key")
        if (not isinstance(key, str) or not key or len(key) > MAX_KEY
                or any(not (c.isalnum() or c in "-_.:/@+") for c in key)):
            return
        try:
            self._engine.deliver_batch("event", limit=1, dedupe_key=key)
        except Exception:
            return
