from __future__ import annotations

from datetime import datetime, timezone
import copy
import hashlib
import json
import logging
import os
import re
import secrets
import threading
from pathlib import Path
from typing import Any, Callable

from source_wake import SourceWakeState
from notice_continuation import NOTICE_CONTINUATION
from desktop_notice_witness import WITNESS_MARKER


JOURNAL_VERSION = 2
MAX_JOURNAL_RECORDS = 512
MAX_RECEIPT_SUMMARIES_PER_SOURCE = 64
MAX_STARTUP_SCAN = 4096
_SOURCE_KEY_PATTERN = re.compile(r"^[0-9a-f]{64}$")

RECEIVED = "received"
WAITING = "waiting"
LAUNCHING = "launching"
RUNNING = "running"
FINISHED = "finished"
FAILED = "failed"
UNCERTAIN = "uncertain"

LIFECYCLE_STATES = {RECEIVED, WAITING, LAUNCHING, RUNNING, FINISHED, FAILED, UNCERTAIN}
TERMINAL_LIFECYCLE = {FINISHED, FAILED, UNCERTAIN}
ACTIVE_LIFECYCLE = {WAITING, LAUNCHING, RUNNING}

_VALID_TRANSITIONS: dict[str, set[str]] = {
    RECEIVED: {WAITING, LAUNCHING, FINISHED, FAILED, UNCERTAIN},
    WAITING: {LAUNCHING, WAITING, FINISHED, FAILED},
    LAUNCHING: {WAITING, RUNNING, FINISHED, FAILED, UNCERTAIN},
    RUNNING: {FINISHED, FAILED, UNCERTAIN},
}

VISIBLE_MAP: dict[str, tuple[str, str]] = {
    RECEIVED: ("queued", "\u0412\u043e\u0437\u0432\u0440\u0430\u0442 \u043f\u043e\u043b\u0443\u0447\u0435\u043d"),
    WAITING: (
        "queued",
        "Результат сохранён, ожидает передачи в Codex",
    ),
    LAUNCHING: (
        "queued",
        "\u0417\u0430\u043f\u0443\u0441\u043a\u0430\u0435\u0442 \u043e\u0431\u0440\u0430\u0431\u043e\u0442\u043a\u0443 \u0432\u043e\u0437\u0432\u0440\u0430\u0442\u0430",
    ),
    RUNNING: ("working", "Codex \u043f\u0440\u0438\u043d\u0438\u043c\u0430\u0435\u0442 \u0440\u0435\u0437\u0443\u043b\u044c\u0442\u0430\u0442 <provider>"),
    FINISHED: (
        "completed",
        "\u041e\u0431\u0440\u0430\u0431\u043e\u0442\u043a\u0430 \u0432\u043e\u0437\u0432\u0440\u0430\u0442\u0430 \u0437\u0430\u0432\u0435\u0440\u0448\u0435\u043d\u0430 \u2014 \u043e\u0442\u043a\u0440\u044b\u0442\u044c \u0437\u0430\u0434\u0430\u0447\u0443",
    ),
}

FAILED_LABEL = "\u041d\u0435\u0432\u043e\u0437\u043c\u043e\u0436\u043d\u043e \u043e\u0431\u0440\u0430\u0431\u043e\u0442\u0430\u0442\u044c \u0432\u043e\u0437\u0432\u0440\u0430\u0442"
UNCERTAIN_LABEL = (
    "\u041e\u0431\u0440\u0430\u0431\u043e\u0442\u043a\u0430 \u043c\u043e\u0433\u043b\u0430 \u043d\u0430\u0447\u0430\u0442\u044c\u0441\u044f;"
    " \u0430\u0432\u0442\u043e\u043c\u0430\u0442\u0438\u0447\u0435\u0441\u043a\u0438\u0439 \u043f\u043e\u0432\u0442\u043e\u0440 \u043e\u0441\u0442\u0430\u043d\u043e\u0432\u043b\u0435\u043d"
)

REPLAYABLE_LIFECYCLE = {RECEIVED, WAITING, LAUNCHING, RUNNING}

# Providers that may use the exact owner Desktop CLI queue for a fresh bound
# receipt, and therefore also keep the exact manual Monitor pickup when the
# queue is disabled, paused or unavailable. Unknown providers are rejected.
QUEUE_RETURN_PROVIDERS = frozenset({"opencode", "codex"})

PROVIDER_DISPLAY = {"opencode": "OpenCode", "codex": "Codex", "cowork": "Коворк"}


def _local_app_data() -> Path:
    value = os.environ.get("LOCALAPPDATA")
    if not value:
        raise RuntimeError("LOCALAPPDATA is not configured")
    return Path(value)


def journal_dir() -> Path:
    return _local_app_data() / "opencode-bridge" / "relay" / "return-journal"


def outbox_dir() -> Path:
    return _local_app_data() / "opencode-bridge" / "relay" / "status-outbox"


def _atomic_json_write(path: Path, payload: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(f".{path.name}.{os.getpid()}.{secrets.token_hex(4)}.tmp")
    with temporary.open("w", encoding="utf-8") as stream:
        stream.write(json.dumps(payload, ensure_ascii=False, separators=(",", ":")))
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(temporary, path)


def _parse_time(value: Any) -> datetime | None:
    if not isinstance(value, str):
        return None
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=timezone.utc)
    return parsed.astimezone(timezone.utc)


def _make_job_id(provider: str, completion_id: str, binding_generation: str) -> str:
    raw = f"{provider}\0{completion_id}\0{binding_generation}"
    return hashlib.sha256(raw.encode("utf-8")).hexdigest()


def _source_key(source_task_id: str) -> str:
    digest = hashlib.sha256(source_task_id.encode("utf-8")).hexdigest()
    return digest


def _journal_path(source_key: str) -> Path:
    return journal_dir() / f"{source_key}.json"


def _outbox_path(source_key: str, sequence: int) -> Path:
    return outbox_dir() / source_key / f"{sequence:012d}.json"


def _validate_transition(old: str, new: str) -> bool:
    allowed = _VALID_TRANSITIONS.get(old)
    if allowed is None:
        return False
    return new in allowed


class ReturnRecord:
    __slots__ = (
        "job_id",
        "provider",
        "source_task_id",
        "source_key",
        "completion_id",
        "binding_generation",
        "cursor",
        "terminal_phase",
        "workspace",
        "session_id",
        "opencode_session_id",
        "codex_thread_id",
        "lifecycle",
        "created_at",
        "updated_at",
        "launched_at",
        "turn_started_at",
        "turn_id",
        "exit_code",
        "error_class",
        "is_new_turn",
        "sequence",
        "claimed",
        "bookkeeping_closed",
        "agent_id",
        "completed_at",
        "terminal_evidence",
        "delivery_transport",
        "queue_message_id",
    )

    def __init__(
        self,
        provider: str,
        source_task_id: str,
        completion_id: str,
        binding_generation: str,
        *,
        cursor: int = 0,
        terminal_phase: str = "",
        workspace: str = "",
        session_id: str = "",
        opencode_session_id: str = "",
        codex_thread_id: str = "",
        agent_id: str = "",
        completed_at: str = "",
    ) -> None:
        self.source_key = _source_key(source_task_id)
        self.job_id = _make_job_id(provider, completion_id, binding_generation)
        self.provider = provider
        self.source_task_id = source_task_id
        self.completion_id = completion_id
        self.binding_generation = binding_generation
        self.cursor = cursor
        self.terminal_phase = terminal_phase
        self.workspace = workspace
        self.session_id = session_id
        self.opencode_session_id = opencode_session_id
        self.codex_thread_id = codex_thread_id
        self.lifecycle = RECEIVED
        now = datetime.now(timezone.utc).isoformat()
        self.created_at = now
        self.updated_at = now
        self.launched_at: str | None = None
        self.turn_started_at: str | None = None
        self.turn_id: str | None = None
        self.exit_code: int | None = None
        self.error_class: str | None = None
        self.is_new_turn: bool = False
        self.sequence: int = 0
        self.claimed = False
        self.bookkeeping_closed = False
        self.agent_id = agent_id
        self.completed_at = completed_at
        self.terminal_evidence: str | None = None
        self.delivery_transport: str | None = None
        self.queue_message_id: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "job_id": self.job_id,
            "provider": self.provider,
            "source_task_id": self.source_task_id,
            "completion_id": self.completion_id,
            "binding_generation": self.binding_generation,
            "cursor": self.cursor,
            "terminal_phase": self.terminal_phase,
            "workspace": self.workspace,
            "session_id": self.session_id,
            "opencode_session_id": self.opencode_session_id,
            "codex_thread_id": self.codex_thread_id,
            "lifecycle": self.lifecycle,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
            "launched_at": self.launched_at,
            "turn_started_at": self.turn_started_at,
            "turn_id": self.turn_id,
            "exit_code": self.exit_code,
            "error_class": self.error_class,
            "is_new_turn": self.is_new_turn,
            "sequence": self.sequence,
            "claimed": self.claimed,
            "bookkeeping_closed": self.bookkeeping_closed,
            "agent_id": self.agent_id,
            "completed_at": self.completed_at,
            "terminal_evidence": self.terminal_evidence,
            "delivery_transport": self.delivery_transport,
            "queue_message_id": self.queue_message_id,
        }

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> "ReturnRecord":
        record = cls.__new__(cls)
        record.job_id = data["job_id"]
        record.provider = data["provider"]
        record.source_task_id = data["source_task_id"]
        record.source_key = _source_key(data["source_task_id"])
        record.completion_id = data["completion_id"]
        record.binding_generation = data["binding_generation"]
        record.cursor = data.get("cursor", 0)
        record.terminal_phase = data.get("terminal_phase", "")
        record.workspace = data.get("workspace", "")
        record.session_id = data.get("session_id", "")
        record.opencode_session_id = data.get("opencode_session_id", "")
        record.codex_thread_id = data.get("codex_thread_id", "")
        record.lifecycle = data["lifecycle"]
        record.created_at = data["created_at"]
        record.updated_at = data["updated_at"]
        record.launched_at = data.get("launched_at")
        record.turn_started_at = data.get("turn_started_at")
        record.turn_id = data.get("turn_id")
        record.exit_code = data.get("exit_code")
        record.error_class = data.get("error_class")
        record.is_new_turn = data.get("is_new_turn", False)
        record.sequence = data.get("sequence", 0)
        record.claimed = data.get("claimed", False)
        record.bookkeeping_closed = data.get("bookkeeping_closed", False)
        record.agent_id = data.get("agent_id", "")
        record.completed_at = data.get("completed_at", "")
        record.terminal_evidence = data.get("terminal_evidence")
        record.delivery_transport = data.get("delivery_transport")
        record.queue_message_id = data.get("queue_message_id")
        return record


class SourceJournal:
    def __init__(self, source_key: str) -> None:
        self.source_key = source_key
        self.records: list[ReturnRecord] = []
        self.pending_drain: list[str] = []
        self._next_sequence: int = 1
        self.status_outbox: list[dict[str, Any]] = []
        self.source_wake: SourceWakeState | None = None

    def next_sequence(self) -> int:
        seq = self._next_sequence
        self._next_sequence += 1
        return seq

    def add(self, record: ReturnRecord) -> None:
        record.sequence = self.next_sequence()
        self.records.append(record)
        self.status_outbox.append(_build_status_event(self.source_key, record))
        self._persist()

    def update(self, record: ReturnRecord, *, publish_status: bool = True) -> None:
        record.updated_at = datetime.now(timezone.utc).isoformat()
        record.sequence = self.next_sequence()
        if publish_status:
            self.status_outbox.append(_build_status_event(self.source_key, record))
        self._persist()

    def get_by_job(self, job_id: str) -> ReturnRecord | None:
        for record in self.records:
            if record.job_id == job_id:
                return record
        return None

    def get_by_completion(self, completion_id: str) -> ReturnRecord | None:
        for record in reversed(self.records):
            if record.completion_id == completion_id:
                return record
        return None

    def active_records(self) -> list[ReturnRecord]:
        return [r for r in self.records if r.lifecycle in ACTIVE_LIFECYCLE or r.lifecycle == RECEIVED]

    def terminal_records(self) -> list[ReturnRecord]:
        return [r for r in self.records if r.lifecycle in TERMINAL_LIFECYCLE]

    def _trim(self) -> None:
        while len(self.records) > MAX_RECEIPT_SUMMARIES_PER_SOURCE:
            protected = self._wake_pending_jobs()
            removable = next((r for r in self.records
                              if self._retention_eligible(r, protected)), None)
            if removable is None:
                raise RuntimeError("relay_capacity")
            self._remove_record(removable)

    def _wake_pending_jobs(self) -> set[str]:
        if self.source_wake is None:
            return set()
        return {
            row["job_id"]
            for row in self.source_wake.to_dict()["receipts"]
            if row.get("state") in {"pending", "archived"}
        }

    def _retention_eligible(
        self, record: ReturnRecord, protected_jobs: set[str]
    ) -> bool:
        return (
            record.lifecycle in TERMINAL_LIFECYCLE
            and record.bookkeeping_closed
            and record.job_id not in protected_jobs
            # The one-shot Cowork proof remains on disk across Reader restarts.
            # Its exact journal record is the replay fence until pilot retirement.
            and record.provider != "cowork"
        )

    def _remove_record(self, record: ReturnRecord) -> None:
        original_records = list(self.records)
        original_wake = (
            copy.deepcopy(self.source_wake) if self.source_wake is not None else None
        )
        try:
            self.records.remove(record)
            if self.source_wake is not None:
                retained = sorted({item.job_id for item in self.records})
                self.source_wake.prune_acknowledged(
                    self.source_wake.source_id, retained
                )
            self._persist()
        except Exception:
            self.records[:] = original_records
            self.source_wake = original_wake
            raise

    def _persist(self) -> None:
        path = _journal_path(self.source_key)
        payload = {
            "schema_version": JOURNAL_VERSION,
            "source_key": self.source_key,
            "next_sequence": self._next_sequence,
            "records": [r.to_dict() for r in self.records],
            "pending_drain": self.pending_drain,
            "status_outbox": self.status_outbox,
        }
        if self.source_wake is not None:
            payload["source_wake"] = self.source_wake.to_dict()
        _atomic_json_write(path, payload)

    @classmethod
    def load(cls, source_key: str) -> "SourceJournal":
        journal = cls(source_key)
        path = _journal_path(source_key)
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except FileNotFoundError:
            return journal
        except (OSError, ValueError) as error:
            raise RuntimeError("journal_unreadable") from error
        if (
            not isinstance(data, dict)
            or data.get("source_key") != source_key
        ):
            raise RuntimeError("journal_identity_mismatch")
        journal._next_sequence = data.get("next_sequence", 1)
        journal.status_outbox = data.get("status_outbox", [])
        for record_data in data.get("records", []):
            if isinstance(record_data, dict):
                journal.records.append(ReturnRecord.from_dict(record_data))
        journal.pending_drain = [
            item for item in data.get("pending_drain", []) if isinstance(item, str)
        ]
        raw_wake = data.get("source_wake")
        if raw_wake is not None:
            try:
                state = SourceWakeState.from_dict(raw_wake)
            except ValueError as error:
                raise RuntimeError("source_wake_invalid") from error
            if _source_key(state.source_id) != source_key:
                raise RuntimeError("source_wake_identity_mismatch")
            for record in journal.records:
                if record.source_task_id != state.source_id:
                    raise RuntimeError("source_wake_identity_mismatch")
            journal.source_wake = state
        return journal


class ReturnJournal:
    def __init__(self) -> None:
        self._lock = threading.RLock()
        self._journals: dict[str, SourceJournal] = {}
        self._source_locks: dict[str, threading.RLock] = {}
        self._source_locks_guard = threading.Lock()

    def _get_journal(self, source_key: str) -> SourceJournal:
        if source_key not in self._journals:
            self._journals[source_key] = SourceJournal.load(source_key)
        return self._journals[source_key]

    def get_source_lock(self, source_task_id: str) -> threading.RLock:
        source_key = _source_key(source_task_id)
        with self._source_locks_guard:
            lock = self._source_locks.get(source_key)
            if lock is None:
                lock = threading.RLock()
                self._source_locks[source_key] = lock
            return lock

    def intake(
        self,
        provider: str,
        source_task_id: str,
        completion_id: str,
        binding_generation: str,
        *,
        cursor: int = 0,
        terminal_phase: str = "",
        workspace: str = "",
        session_id: str = "",
        opencode_session_id: str = "",
        codex_thread_id: str = "",
        agent_id: str = "",
        completed_at: str = "",
    ) -> ReturnRecord | None:
        with self._lock:
            source_key = _source_key(source_task_id)
            journal = self._get_journal(source_key)

            self._load_all()
            existing = journal.get_by_job(_make_job_id(provider, completion_id, binding_generation))
            if existing is not None:
                return existing

            self._make_room(journal)
            record = ReturnRecord(
                provider, source_task_id, completion_id, binding_generation,
                cursor=cursor,
                terminal_phase=terminal_phase,
                workspace=workspace,
                session_id=session_id,
                opencode_session_id=opencode_session_id,
                codex_thread_id=codex_thread_id,
                agent_id=agent_id,
                completed_at=completed_at,
            )
            journal.add(record)
            self._enforce_global_limit()
            return record

    def transition(
        self,
        job_id: str,
        new_lifecycle: str,
        *,
        turn_id: str | None = None,
        turn_started_at: str | None = None,
        exit_code: int | None = None,
        error_class: str | None = None,
        is_new_turn: bool = False,
        terminal_evidence: str | None = None,
        delivery_transport: str | None = None,
        queue_message_id: str | None = None,
        publish_status: bool = True,
    ) -> ReturnRecord | None:
        with self._lock:
            for journal in self._journals.values():
                record = journal.get_by_job(job_id)
                if record is not None:
                    if not _validate_transition(record.lifecycle, new_lifecycle):
                        return None
                    record.lifecycle = new_lifecycle
                    if turn_id is not None:
                        record.turn_id = turn_id
                    if turn_started_at is not None:
                        record.turn_started_at = turn_started_at
                    if exit_code is not None:
                        record.exit_code = exit_code
                    if error_class is not None:
                        record.error_class = error_class
                    record.is_new_turn = is_new_turn
                    if terminal_evidence is not None:
                        record.terminal_evidence = terminal_evidence
                    if delivery_transport is not None:
                        record.delivery_transport = delivery_transport
                    if queue_message_id is not None:
                        record.queue_message_id = queue_message_id
                    if new_lifecycle == LAUNCHING:
                        record.launched_at = datetime.now(timezone.utc).isoformat()
                    if new_lifecycle == RUNNING and turn_started_at:
                        record.turn_started_at = turn_started_at
                    journal.update(record, publish_status=publish_status)
                    return record
            return None

    def get_active_for_source(self, source_task_id: str) -> list[ReturnRecord]:
        with self._lock:
            source_key = _source_key(source_task_id)
            journal = self._get_journal(source_key)
            return journal.active_records()

    def get_record(self, job_id: str) -> ReturnRecord | None:
        with self._lock:
            for journal in self._journals.values():
                record = journal.get_by_job(job_id)
                if record is not None:
                    return record
            return None

    def pending_drain_items(self, source_task_id: str) -> list[str]:
        with self._lock:
            source_key = _source_key(source_task_id)
            journal = self._get_journal(source_key)
            return list(journal.pending_drain)

    def clear_pending_drain(self, source_task_id: str) -> None:
        with self._lock:
            source_key = _source_key(source_task_id)
            journal = self._get_journal(source_key)
            journal.pending_drain.clear()
            journal._persist()

    def enqueue_drain(self, source_task_id: str, job_id: str) -> None:
        with self._lock:
            source_key = _source_key(source_task_id)
            journal = self._get_journal(source_key)
            if job_id not in journal.pending_drain:
                journal.pending_drain.append(job_id)
                journal._persist()

    def count_all(self) -> int:
        with self._lock:
            return sum(len(j.records) for j in self._journals.values())

    def _load_all(self) -> None:
        # The directory also contains journals owned by other Bridge modules.
        # Only canonical SHA256 source-key names belong to this journal schema.
        paths = [path for path in journal_dir().glob("*.json")
                 if _SOURCE_KEY_PATTERN.fullmatch(path.stem)]
        if len(paths) > MAX_STARTUP_SCAN:
            raise RuntimeError("relay_scan_capacity")
        for path in paths:
            self._get_journal(path.stem)

    def _make_room(self, target: SourceJournal) -> None:
        def remove_one(journals: list[SourceJournal]) -> bool:
            for item in journals:
                protected = item._wake_pending_jobs()
                removable = next((r for r in item.records
                                  if item._retention_eligible(r, protected)), None)
                if removable is not None:
                    item._remove_record(removable)
                    return True
            return False
        while len(target.records) >= MAX_RECEIPT_SUMMARIES_PER_SOURCE:
            if not remove_one([target]):
                raise RuntimeError("relay_source_capacity")
        while self.count_all() >= MAX_JOURNAL_RECORDS:
            if not remove_one(list(self._journals.values())):
                raise RuntimeError("relay_global_capacity")

    def _enforce_global_limit(self) -> None:
        if self.count_all() > MAX_JOURNAL_RECORDS:
            raise RuntimeError("relay_global_capacity")

    def mark_bookkeeping(self, job_id: str, *, claimed: bool = False,
                         closed: bool = False) -> None:
        with self._lock:
            record = self.get_record(job_id)
            if record is None:
                raise RuntimeError("unknown_return")
            record.claimed = record.claimed or claimed
            record.bookkeeping_closed = record.bookkeeping_closed or closed
            self._get_journal(record.source_key)._persist()

    def accept_pickup_receipt(
        self,
        source_task_id: str,
        job_id: str,
        *,
        binding_lock: Callable[[ReturnRecord], Any],
        validate: Callable[[ReturnRecord], bool],
        acceptance_evidence: str = "source_pickup_accepted",
    ) -> dict[str, Any]:
        """Atomically persist canonical pickup acceptance with its wake ACK.

        ``validate`` rechecks the exact read token and provider generation while
        the caller-supplied provider binding lock is held. The journal write is
        the durable boundary; provider bookkeeping belongs to the caller after
        this method returns.
        """
        source_lock = self.get_source_lock(source_task_id)
        with source_lock:
            with self._lock:
                source = self._get_journal(_source_key(source_task_id))
                record = source.get_by_job(job_id)
                if record is None or record.source_task_id != source_task_id:
                    raise RuntimeError("pickup_receipt_missing")
                if (record.turn_started_at or record.turn_id
                        or record.lifecycle in {LAUNCHING, RUNNING, FAILED, UNCERTAIN}):
                    raise RuntimeError("pickup_receipt_ineligible")
                already = (
                    record.lifecycle == FINISHED
                    and record.terminal_evidence == acceptance_evidence
                )
                if record.lifecycle not in {RECEIVED, WAITING, FINISHED}:
                    raise RuntimeError("pickup_receipt_ineligible")
                with binding_lock(record):
                    if validate(record) is not True:
                        raise RuntimeError("pickup_binding_or_token_stale")

                    wake = source.source_wake
                    wake_row = None
                    if wake is not None:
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
                        if exact:
                            wake_row = exact[0]

                    # Snapshot all mutable in-memory fields and the exact file
                    # bytes so even a persist wrapper that raises after replace
                    # can roll the operation back to its previous durable state.
                    previous_fields = {name: getattr(record, name)
                                       for name in ReturnRecord.__slots__}
                    previous_sequence = source._next_sequence
                    previous_outbox = copy.deepcopy(source.status_outbox)
                    previous_wake = copy.deepcopy(source.source_wake)
                    path = _journal_path(source.source_key)
                    try:
                        previous_disk = path.read_bytes() if path.exists() else None
                    except OSError as error:
                        raise RuntimeError("journal_unreadable") from error
                    latest = bool(source.records and max(source.records, key=lambda item: item.sequence)
                                  is record)
                    changed = False
                    try:
                        if wake_row is not None:
                            ack = wake.acknowledge_receipt(
                                source_task_id,
                                {key: wake_row[key] for key in
                                 ("provider", "completion_id", "binding_generation", "job_id")},
                                verified=True,
                            )
                            if ack.get("status") not in {"acknowledged", "duplicate"}:
                                raise RuntimeError("source_receipt_not_observed")
                            changed = ack.get("status") == "acknowledged"
                        if not already:
                            if record.lifecycle != FINISHED:
                                record.lifecycle = FINISHED
                            record.terminal_evidence = acceptance_evidence
                            record.updated_at = datetime.now(timezone.utc).isoformat()
                            record.sequence = source.next_sequence()
                            if latest:
                                source.status_outbox.append(
                                    _build_status_event(source.source_key, record)
                                )
                            changed = True
                        if changed:
                            source._persist()
                    except Exception:
                        for name, value in previous_fields.items():
                            setattr(record, name, value)
                        source._next_sequence = previous_sequence
                        source.status_outbox[:] = previous_outbox
                        source.source_wake = previous_wake
                        try:
                            if previous_disk is None:
                                if path.exists():
                                    path.unlink()
                            else:
                                temporary = path.with_name(
                                    f".{path.name}.{os.getpid()}.{secrets.token_hex(4)}.rollback"
                                )
                                with temporary.open("wb") as stream:
                                    stream.write(previous_disk)
                                    stream.flush()
                                    os.fsync(stream.fileno())
                                os.replace(temporary, path)
                        except OSError:
                            # Keep the original operation error; callers still
                            # see a failed acceptance and can diagnose the WAL.
                            pass
                        raise
                    return {
                        "accepted": True,
                        "already_accepted": already,
                        "card_updated": latest and not already,
                        "wake_acknowledged": wake_row is not None,
                    }

    def all_records(self) -> list[ReturnRecord]:
        with self._lock:
            self._load_all()
            return [r for j in self._journals.values() for r in j.records]

    def refresh_presentation(self, job_id: str, expected_sequence: int) -> ReturnRecord | None:
        """Reissue only an existing active card; keep delivery evidence untouched."""
        with self._lock:
            record = self.get_record(job_id)
            if (record is None or record.sequence != expected_sequence
                    or record.lifecycle not in ACTIVE_LIFECYCLE | {RECEIVED}):
                return None
            source = self._get_journal(record.source_key)
            record.sequence = source.next_sequence()
            source.status_outbox.append(_build_status_event(source.source_key, record))
            source._persist()
            return record

    def reconcile_startup(self, source_task_id: str) -> list[ReturnRecord]:
        with self._lock:
            source_key = _source_key(source_task_id)
            journal = self._get_journal(source_key)
            reconciled: list[ReturnRecord] = []
            for record in journal.active_records():
                if record.lifecycle in {LAUNCHING, RUNNING}:
                    if _validate_transition(record.lifecycle, UNCERTAIN):
                        self.transition(record.job_id, UNCERTAIN, error_class="process_restart")
                        reconciled.append(record)
            if reconciled:
                journal._persist()
            return reconciled

    def startup_scan(self) -> list[ReturnRecord]:
        with self._lock:
            self._load_all()
            sources = {r.source_task_id for j in self._journals.values() for r in j.records}
            reconciled = []
            for source in sources:
                reconciled.extend(self.reconcile_startup(source))
            return reconciled

    _SOURCE_WAKE_OPERATIONS = frozenset(
        {
            "intake_receipt",
            "prepare_notice",
            "record_submission",
            "consume_notice",
            "list_pending",
            "acknowledge_receipt",
            "archive_receipts",
            "source_terminal",
            "status",
            "prune_acknowledged",
            "open_manual_pickup",
            "resolve_notice_manual",
            "close_visible_notice",
        }
    )

    def source_wake_snapshot(self, source_task_id: str) -> dict[str, Any] | None:
        """Return an independent read-only copy of the cached wake metadata."""
        SourceWakeState.create(source_task_id)
        source_key = _source_key(source_task_id)
        with self.get_source_lock(source_task_id):
            with self._lock:
                journal = self._get_journal(source_key)
                if journal.source_wake is None:
                    return None
                return copy.deepcopy(journal.source_wake.to_dict())

    def update_source_wake(
        self,
        source_task_id: str,
        operation: str,
        *args: Any,
        create: bool = False,
        **kwargs: Any,
    ) -> Any:
        """Run one whitelisted engine operation on the cached state.

        The exact validated source UUID is injected as the first engine
        argument. Absent state requires explicit create=True. The cached object
        survives normal mutations; engine or persistence failures restore the
        pre-call state, and the file is written only when the state changed.
        """
        SourceWakeState.create(source_task_id)
        if not isinstance(operation, str) or operation not in self._SOURCE_WAKE_OPERATIONS:
            raise ValueError("unsupported source_wake operation")
        source_key = _source_key(source_task_id)
        with self.get_source_lock(source_task_id):
            with self._lock:
                journal = self._get_journal(source_key)
                original = (
                    copy.deepcopy(journal.source_wake)
                    if journal.source_wake is not None
                    else None
                )
                before = (
                    copy.deepcopy(journal.source_wake.to_dict())
                    if journal.source_wake is not None
                    else None
                )
                if journal.source_wake is None:
                    if not create:
                        raise RuntimeError("source_wake_absent")
                    journal.source_wake = SourceWakeState.create(source_task_id)
                state = journal.source_wake
                try:
                    result = getattr(state, operation)(source_task_id, *args, **kwargs)
                    after = state.to_dict()
                    if after != before:
                        journal._persist()
                except Exception:
                    journal.source_wake = original
                    raise
                return copy.deepcopy(result)


_GLOBAL_JOURNAL = ReturnJournal()


def get_journal() -> ReturnJournal:
    return _GLOBAL_JOURNAL


class StatusOutbox:
    def __init__(self) -> None:
        self._lock = threading.Lock()

    def publish(
        self,
        source_task_id: str,
        record: ReturnRecord,
        *,
        publisher: Callable[[dict[str, Any]], tuple[int, str]] | None = None,
    ) -> tuple[int, str]:
        source_key = _source_key(source_task_id)
        event = _build_status_event(source_key, record)
        path = _outbox_path(source_key, record.sequence)
        _atomic_json_write(path, {"schema_version": 1, "event": event})
        if publisher is not None:
            try:
                status, body = publisher(event)
                if status in (202, 409):
                    try:
                        path.unlink(missing_ok=True)
                    except OSError:
                        pass
                    return status, body
                return status, body
            except Exception as error:
                return 500, type(error).__name__
        return 202, "queued"

    def replay_on_reconnect(
        self,
        publisher: Callable[[dict[str, Any]], tuple[int, str]],
    ) -> int:
        with self._lock:
            return self._replay_locked(publisher)

    def _replay_locked(self, publisher) -> int:
        published = 0
        outbox_root = outbox_dir()
        if not outbox_root.exists():
            return 0
        for source_dir in sorted(outbox_root.iterdir())[:MAX_STARTUP_SCAN]:
            if not source_dir.is_dir():
                continue
            for path in sorted(source_dir.glob("*.json")):
                try:
                    wrapper = json.loads(path.read_text(encoding="utf-8"))
                    event = wrapper.get("event") if isinstance(wrapper, dict) else None
                except (OSError, ValueError):
                    event = None
                if not isinstance(event, dict):
                    path.unlink(missing_ok=True)
                    continue
                try:
                    status, _body = publisher(event)
                except Exception:
                    break
                if status in (202, 409):
                    path.unlink(missing_ok=True)
                    published += 1
                else:
                    break
        return published


def _build_status_event(source_key: str, record: ReturnRecord) -> dict[str, Any]:
    agent_id = relay_agent_id(record.source_task_id)
    session_id = relay_session_id(record.source_task_id)
    phase, label = visible_state(record.lifecycle, record.provider)
    if (
        record.lifecycle == FINISHED
        and record.terminal_evidence == "monitor_pickup_ready"
    ):
        display = PROVIDER_DISPLAY.get(record.provider, record.provider)
        label = f"Результат {display} сохранён — напишите задаче забрать его"
    if record.lifecycle == FINISHED and record.terminal_evidence == "source_pickup_accepted":
        label = "Результат Codex принят в исходной задаче"
    if record.lifecycle == FINISHED and record.terminal_evidence == "desktop_queue_accepted":
        label = "Возврат поставлен в очередь Codex"
    if record.lifecycle == UNCERTAIN and record.delivery_transport == "desktop_queue":
        label = "Доставка в Codex не подтверждена — результат сохранён, повтор остановлен"
    action = label
    if record.lifecycle == WAITING and record.error_class == "unstarted_busy":
        label = "Результат сохранён — откройте задачу Codex"
        action = ("Автопередача остановилась до запуска хода. Откройте исходную "
                  "задачу и напишите: «забери сохранённый возврат Codex».")
    now = datetime.now(timezone.utc).isoformat()
    return {
        "protocol_version": "1.0",
        "event_id": f"relay-status:{source_key}:{record.sequence}",
        "sequence": record.sequence,
        "occurred_at": record.updated_at or now,
        "provider": "codex",
        "session_id": session_id,
        "agent_id": agent_id,
        "parent_agent_id": None,
        "event_type": "agent.discovered",
        "payload": {
            "project": {"id": f"project:{source_key}", "name": "Relay Return", "path": None},
            "task": {"title": label, "detail": None},
            "phase": phase,
            "coordination": coordination_for_return(record),
            "started_at": record.launched_at or record.created_at,
            "current_action": action,
            "result": {
                "summary": label,
                "outcome": "success" if record.lifecycle == FINISHED else "failure",
                "completed_at": record.updated_at or now,
                "unread": record.terminal_evidence != "source_pickup_accepted",
            } if record.lifecycle in TERMINAL_LIFECYCLE else None,
            "navigation": {
                "kind": "task",
                "label": "\u041e\u0442\u043a\u0440\u044b\u0442\u044c \u0432 Codex",
                "target": record.source_task_id,
            },
            **({"return_receipt": {
                "session_id": record.opencode_session_id,
                "completion_id": record.completion_id,
                "phase": record.terminal_phase,
                "workspace": record.workspace,
            }} if (
                record.provider == "opencode"
                and (record.lifecycle == FINISHED and record.terminal_evidence in {
                    "monitor_pickup_ready", "desktop_queue_accepted"
                } or record.lifecycle == UNCERTAIN and record.delivery_transport == "desktop_queue")
                and record.terminal_phase in {"completed", "failed", "cancelled"}
                and record.opencode_session_id.startswith("ses_")
            ) else {}),
        },
    }


COORDINATION_STATES = frozenset({
    "working", "return_pending", "manual_pickup", "delivery_uncertain",
    "retry_waiting", "accepted",
})
COORDINATION_TRANSPORTS = frozenset({
    "headless", "desktop_queue", "manual", "unknown",
})


def coordination_for_return(record: ReturnRecord) -> dict[str, str]:
    """Project exact Relay delivery evidence into the closed overview contract."""
    if record.lifecycle in {LAUNCHING, RUNNING}:
        state = "working"
    elif record.lifecycle == FINISHED and record.terminal_evidence == "source_pickup_accepted":
        state = "accepted"
    elif record.lifecycle in {UNCERTAIN, FAILED}:
        state = "delivery_uncertain"
    elif record.lifecycle == FINISHED and record.terminal_evidence == "desktop_queue_accepted":
        state = "return_pending"
    elif (
        record.lifecycle == FINISHED and record.terminal_evidence == "monitor_pickup_ready"
    ) or (record.lifecycle == WAITING and record.error_class == "unstarted_busy"):
        state = "manual_pickup"
    elif record.lifecycle in {RECEIVED, WAITING}:
        state = "retry_waiting"
    elif record.lifecycle == FINISHED:
        state = "return_pending"
    else:
        state = "delivery_uncertain"

    transport = record.delivery_transport
    if transport not in COORDINATION_TRANSPORTS:
        if state in {"manual_pickup", "accepted"}:
            transport = "manual"
        elif record.lifecycle in {LAUNCHING, RUNNING}:
            transport = "headless"
        else:
            transport = "unknown"
    return {"state": state, "transport": transport}


def source_status_probe(
    source_task_id: str,
    *,
    client_factory: Callable[[], Any] | None = None,
) -> str:
    if client_factory is None:
        try:
            from codex_app_reader import CodexAppClient, _find_codex_app_server_command

            client_factory = lambda: CodexAppClient(
                command=_find_codex_app_server_command()
            )
        except Exception:
            return "unavailable"

    try:
        from codex_app_reader import capture_thread_anchor

        anchor = capture_thread_anchor(
            source_task_id, client_factory=client_factory
        )
    except Exception:
        # Reader failures establish no model activity. Desktop can retain writer
        # ownership even after a completed turn.
        return "unavailable"

    turn_status = anchor.get("turn_status")
    turn_id = anchor.get("turn_id")

    if turn_id is None:
        return "idle"

    if isinstance(turn_status, str):
        terminal_statuses = {"completed", "failed", "cancelled", "interrupted"}
        if turn_status.lower() in terminal_statuses:
            return "idle"

    return "active"




def parse_jsonl_events(lines: list[str]) -> dict[str, Any]:
    result: dict[str, Any] = {
        "started": False,
        "turn_id": None,
        "turn_started_at": None,
        "terminal": False,
        "terminal_phase": None,
        "exit_code": None,
        "error_class": None,
        "model_text_bytes": 0,
    }
    for line in lines:
        line = line.strip()
        if not line:
            continue
        try:
            event = json.loads(line)
        except (json.JSONDecodeError, ValueError):
            continue
        if not isinstance(event, dict):
            continue
        event_type = event.get("type", "")
        if event_type == "thread.started":
            pass
        elif event_type == "turn.started":
            result["started"] = True
            result["turn_id"] = event.get("turn_id")
            result["turn_started_at"] = event.get("started_at")
        elif event_type == "turn.delta":
            text = event.get("text", "")
            if isinstance(text, str):
                result["model_text_bytes"] += len(text.encode("utf-8"))
        elif event_type in ("turn.completed", "turn.failed", "turn.cancelled"):
            result["terminal"] = True
            result["terminal_phase"] = event_type.split(".")[1]
        elif event_type == "error":
            result["terminal"] = True
            result["terminal_phase"] = "failed"
            result["error_class"] = event.get("error_class", "unknown")
    return result


class ReturnDispatcher:
    """One execution engine for both providers; publication never launches work."""

    def __init__(self, journal=None, *, status_probe=source_status_probe,
                 runner=None, command_prefix=None, on_state_change=None,
                 outbox=None, providers=None, publisher=None,
                 monitor_pickup_providers=None, queue_config=None, queue_runner=None,
                 coalesced_queue=False, queue_wake=None, delivery_witness=None):
        from relay_runner import run_stream
        from desktop_queue import config_for_source, submit_queue
        self._journal = journal or get_journal()
        self._status_probe = status_probe
        self._runner = runner or run_stream
        self._command_prefix = command_prefix
        self._on_state_change = on_state_change
        self._outbox = outbox or StatusOutbox()
        self._providers = providers
        self._publisher = publisher
        self._monitor_pickup_providers = frozenset(monitor_pickup_providers or ())
        self._queue_config = queue_config or config_for_source
        self._queue_runner = queue_runner or submit_queue
        self._queue_wake = queue_wake
        self._delivery_witness = delivery_witness
        self._recovered = False
        self._wake_requested = set()
        if type(coalesced_queue) is not bool:
            raise ValueError("coalesced_queue must be a boolean")
        self._coalesced_queue = coalesced_queue

    @staticmethod
    def _wake_receipt(record):
        return dict(provider=record.provider, completion_id=record.completion_id,
                    binding_generation=record.binding_generation, job_id=record.job_id,
                    workspace=record.workspace, session=record.session_id)

    def _coalesced_record_update(self, record, state=None, **evidence):
        """Atomic record WAL/rollback; only the newest record publishes a card."""
        with self._journal._lock:
            source = self._journal._get_journal(record.source_key)
            before = {name: copy.deepcopy(getattr(record, name)) for name in record.__slots__}
            old_sequence = source._next_sequence
            old_outbox = copy.deepcopy(source.status_outbox)
            try:
                if state is not None and state != record.lifecycle:
                    if not _validate_transition(record.lifecycle, state):
                        raise RuntimeError("invalid_return_transition")
                    record.lifecycle = state
                for name, value in evidence.items():
                    setattr(record, name, value)
                if state == LAUNCHING:
                    record.launched_at = datetime.now(timezone.utc).isoformat()
                source.update(record, publish_status=source.records[-1].job_id == record.job_id)
            except Exception:
                for name, value in before.items():
                    setattr(record, name, value)
                source._next_sequence = old_sequence
                source.status_outbox[:] = old_outbox
                raise
        # Publication and optional callbacks run outside the global journal lock.
        self._notify(record)
        return record

    def _coalesced_manual(self, record, error_class=None):
        if record.lifecycle not in {RECEIVED, WAITING, LAUNCHING, FINISHED}:
            return record
        self._coalesced_record_update(record, FINISHED,
                                      terminal_evidence="monitor_pickup_ready",
                                      error_class=error_class)
        self._coalesced_bookkeeping(record, closed=True)
        return record

    def _coalesced_bookkeeping(self, record, *, claimed=False, closed=False):
        """Persist flags without status publication, restoring them on write failure."""
        with self._journal._lock:
            source = self._journal._get_journal(record.source_key)
            before = record.claimed, record.bookkeeping_closed
            record.claimed = record.claimed or claimed
            record.bookkeeping_closed = record.bookkeeping_closed or closed
            try:
                source._persist()
            except Exception:
                record.claimed, record.bookkeeping_closed = before
                raise

    def _coalesced_claim(self, record):
        if record.claimed:
            return True
        if (self._providers is not None
                and (not self._providers.validate(record) or not self._providers.claim(record))):
            self._coalesced_record_update(record, FAILED, error_class="stale_binding")
            self._coalesced_bookkeeping(record, closed=True)
            return False
        self._coalesced_bookkeeping(record, claimed=True)
        return True

    def _notice_members(self, plan):
        """Resolve every immutable identity against the actual claimed journal."""
        source = plan["source_id"]
        members = []
        seen = set()
        for receipt in plan["receipts"]:
            record = self._journal.get_record(receipt["job_id"])
            if (record is None or record.job_id in seen or not record.claimed
                    or record.source_task_id != source
                    or record.provider not in QUEUE_RETURN_PROVIDERS
                    or any(getattr(record, key) != receipt[key] for key in
                           ("provider", "completion_id", "binding_generation", "job_id"))
                    or (record.provider == "opencode" and record.codex_thread_id != source)
                    or record.lifecycle not in {WAITING, LAUNCHING, FINISHED}
                    or (record.lifecycle == FINISHED
                        and record.terminal_evidence != "monitor_pickup_ready")
                    or self._providers is None or not self._providers.validate(record)):
                return None
            seen.add(record.job_id)
            members.append(record)
        return members if members and len(members) == plan["count"] else None

    def _prepared_notice_current(self, plan):
        snapshot = self._journal.source_wake_snapshot(plan["source_id"])
        if snapshot is None:
            return False
        notice = next((n for n in snapshot["notices"] if not n["closed"]), None)
        identities = {"|".join(r[key] for key in
                     ("provider", "completion_id", "binding_generation", "job_id"))
                      for r in plan["receipts"]}
        return (notice is not None and notice["notice_id"] == plan["notice_id"]
                and notice["queue_state"] == "prepared"
                and set(notice["receipts"]) == identities
                and len(notice["receipts"]) == len(plan["receipts"]))

    @staticmethod
    def _source_notice_prompt(plan):
        # Queue text can survive every compaction. Keep the protocol in the
        # authenticated pickup response, and the two exact routing IDs here.
        return ("PetCrew source return notice. Call relay_consume_notice("
                f"source_thread_id={plan['source_id']}, notice_id={plan['notice_id']}). "
                "Follow its instructions for relay_list_returns.")

    @staticmethod
    def _legacy_source_notice_prompt(plan):
        # Match queued v1 messages verbatim across a Reader restart.
        source, notice = plan["source_id"], plan["notice_id"]
        cowork = ("For a listed cowork receipt use cowork_read_return and cowork_accept_return "
                  "with its exact source_thread_id, session_id and completion_id. "
                  if any((row.partition("|")[0] if isinstance(row, str) else row["provider"])
                         == "cowork" for row in plan["receipts"]) else "")
        return (f"PetCrew source return notice. source_thread_id={source}; notice_id={notice}. "
                f"Call relay_consume_notice with source_thread_id={source}, notice_id={notice}; "
                f"then relay_list_returns with source_thread_id={source}. "
                "Read each listed exact provider receipt once, reconcile it with the original "
                "authorized outcome and current artifacts, then accept that exact read token. "
                "Keep unread or unavailable receipts for explicit manual reconciliation. " + cowork +
                "Process this internal notice quietly. " + NOTICE_CONTINUATION + " "
                "Report only a verified user-plan milestone, a changed "
                "project blocker, or a decision requiring Owner. Resolve a delivered notice "
                "with the fresh list token after reconciliation.")

    def _submit_source_notice(self, plan):
        """Send an already-persisted plan once through the existing queue runner."""
        from desktop_queue import QueueEvidence
        source = plan["source_id"]
        with self._journal.get_source_lock(source):
            if not self._prepared_notice_current(plan):
                return "stale"
            members = self._notice_members(plan)
            executable = self._queue_config(source)
            if members is None or executable is None:
                self._journal.update_source_wake(source, "record_submission", plan["notice_id"],
                                                 outcome="no_spawn")
                for receipt in plan["receipts"]:
                    record = self._journal.get_record(receipt["job_id"])
                    if record is not None and record.source_task_id == source:
                        self._coalesced_manual(record, "queue_admission_changed" if executable is None
                                               else "stale_binding")
                return "pickup_ready"
            try:
                for record in members:
                    if record.lifecycle == WAITING:
                        self._coalesced_record_update(record, LAUNCHING,
                                                      delivery_transport="desktop_queue")
                # WAL publication may execute arbitrary owner callbacks. Validate
                # all members, the exact prepared lease and admission afterwards.
                failure = None
                if not self._prepared_notice_current(plan):
                    failure = 'notice_lease_changed'
                elif self._notice_members(plan) is None:
                    failure = 'stale_binding'
                elif self._queue_config(source) != executable:
                    failure = 'queue_admission_changed'
                elif self._notice_members(plan) is None:
                    failure = 'stale_binding'
                if failure is not None:
                    if self._prepared_notice_current(plan):
                        self._journal.update_source_wake(source, "record_submission", plan["notice_id"],
                                                         outcome="no_spawn")
                    for record in members:
                        self._coalesced_manual(record, failure)
                    return "pickup_ready"
            except Exception:
                # Nothing was spawned. Durable prepared intent blocks a second
                # attempt even if storing this no-spawn proof also fails.
                if self._prepared_notice_current(plan):
                    self._journal.update_source_wake(source, "record_submission", plan["notice_id"],
                                                     outcome="no_spawn")
                for record in members:
                    if record.lifecycle == LAUNCHING:
                        self._coalesced_manual(record, "pre_submission_failed")
                raise
            prompt = self._source_notice_prompt(plan)
            if self._delivery_witness is not None:
                prompt += WITNESS_MARKER
            try:
                evidence = self._queue_runner(executable, source, prompt, members[0].workspace)
            except Exception:
                evidence = QueueEvidence(error_class="runner_exception", spawned=True)
            if not isinstance(evidence, QueueEvidence):
                evidence = QueueEvidence(error_class="invalid_runner_evidence", spawned=True)
            accepted = (evidence.accepted and evidence.queue_message_id is not None
                        and evidence.exit_code == 0 and evidence.error_class is None)
            outcome = "queued" if accepted else (
                "no_spawn" if evidence.error_class == "spawn_failed" and not evidence.spawned
                else "uncertain")
            # Preserve measured notice proof before any per-record update. Failed
            # persistence leaves prepared->uncertain recovery, never a retry.
            submission = self._journal.update_source_wake(
                source, "record_submission", plan["notice_id"], outcome=outcome,
                queue_message_id=evidence.queue_message_id if accepted else None,
                retryable_no_spawn=(evidence.error_class == "spawn_failed"
                                    and evidence.spawned is False))
            if submission["queue_state"] == "queued":
                for record in members:
                    self._coalesced_record_update(record, FINISHED, exit_code=0,
                        terminal_evidence="desktop_queue_accepted", delivery_transport="desktop_queue",
                        queue_message_id=submission["queue_message_id"], error_class=None)
                    if self._providers.complete(record):
                        self._coalesced_bookkeeping(record, closed=True)
                if self._queue_wake is not None and any(
                    record.terminal_phase == "completed" for record in members
                ):
                    try:
                        wake = self._queue_wake(source)
                    except Exception:
                        wake = None
                    if not isinstance(wake, dict) or wake.get("accepted") is not True:
                        logging.getLogger(__name__).warning(
                            "Native wake failed for queued Relay notice %s", plan["notice_id"]
                        )
                return "queued"
            if submission["queue_state"] == "retained_manual":
                for record in members:
                    self._coalesced_manual(record, evidence.error_class or "spawn_failed")
                return "pickup_ready"
            for record in members:
                if record.lifecycle == LAUNCHING:
                    self._coalesced_record_update(record, UNCERTAIN, exit_code=evidence.exit_code,
                        error_class=evidence.error_class or "missing_queue_receipt",
                        delivery_transport="desktop_queue")
                # Already-FINISHED manual delta keeps its canonical lifecycle;
                # ambiguous delivery is recorded on the exact notice lease.
            return "failed"

    def _close_finished_desktop_slot(self, source):
        if self._delivery_witness is None:
            return False
        wake = self._journal.source_wake_snapshot(source)
        notice = next((item for item in wake["notices"] if not item["closed"]), None)
        if notice is None or notice["queue_state"] != "queued" or notice["delivery_observed"]:
            return False
        prompt = self._source_notice_prompt(notice) + WITNESS_MARKER
        if not self._delivery_witness(source, prompt):
            legacy = self._legacy_source_notice_prompt(notice) + WITNESS_MARKER
            if not self._delivery_witness(source, legacy):
                return False
        return self._journal.update_source_wake(
            source, "close_visible_notice", notice["notice_id"], notice["queue_message_id"]
        )

    def _process_coalesced_event(self, event):
        records = self._journal.all_records()
        sources = {r.source_task_id for r in records if r.lifecycle in {RECEIVED, WAITING}}
        with self._journal._lock:
            sources.update(source.source_wake.source_id for source in self._journal._journals.values()
                           if source.source_wake is not None
                           and source.source_wake.status(source.source_wake.source_id)["notice"] is not None)
        for source in sorted(sources):
            if not self._providers.source_matches_event(source, event):
                continue
            with self._journal.get_source_lock(source):
                if self._journal.source_wake_snapshot(source) is not None:
                    terminal = self._journal.update_source_wake(
                        source, "source_terminal", event["completion_id"],
                        allow_no_spawn_retry=True)
                    plan = terminal["plan"]
                    if terminal["reason"] == "awaiting_notice_delivery" and self._close_finished_desktop_slot(source):
                        plan = self._journal.update_source_wake(source, "prepare_notice")
                    if plan is not None:
                        self._submit_source_notice(plan)
                self.drain_source(source)
        route = self._providers.lookup_event(event)
        if route is None:
            return "unrouted"
        source = route["source_task_id"]
        with self._journal.get_source_lock(source):
            # Publication outside the global lock permits independent sources to
            # progress while this source's queue IO owns its source lock.
            record = self._journal.intake(**route)
            if record.lifecycle in TERMINAL_LIFECYCLE:
                return "stale"
            self._notify(record)
            if record.lifecycle == RECEIVED:
                self._coalesced_record_update(record, WAITING)
            if not self._coalesced_claim(record):
                return "stale"
            if not self._providers.validate(record):
                self._coalesced_record_update(record, FAILED, error_class="stale_binding")
                self._coalesced_bookkeeping(record, closed=True)
                return "stale"
            if record.provider not in self._monitor_pickup_providers:
                return self.drain_source(source)
            enrolled = self._journal.update_source_wake(source, "intake_receipt",
                self._wake_receipt(record), create=True)
            if not enrolled["accepted"]:
                self._coalesced_manual(record, "wake_capacity" if enrolled["overflow"] else None)
                return "pickup_ready"
            self._close_finished_desktop_slot(source)
            plan = self._journal.update_source_wake(source, "prepare_notice")
            if plan is None:
                self._coalesced_manual(record)
                return "pickup_ready"
            return self._submit_source_notice(plan)

    def publish_pending(self):
        # Transition and envelope were one atomic journal write. Stage externally
        # before clearing the WAL envelope, so either side of a crash is replayable.
        with self._journal._lock:
            for source in self._journal._journals.values():
                while source.status_outbox:
                    event = source.status_outbox[0]
                    path = _outbox_path(source.source_key, event["sequence"])
                    _atomic_json_write(path, {"schema_version": 1, "event": event})
                    source.status_outbox.pop(0)
                    source._persist()
        if self._publisher is not None:
            self._outbox.replay_on_reconnect(self._publisher)

    def restore_missing_navigation(self, snapshot):
        """Refresh only a retained Relay card whose transient task link was lost."""
        agents = snapshot.get("agents") if isinstance(snapshot, dict) else None
        if not isinstance(agents, list):
            return 0
        cards = {agent.get("agent_id"): agent for agent in agents
                 if isinstance(agent, dict) and isinstance(agent.get("agent_id"), str)}
        latest = {}
        for record in self._journal.all_records():
            if record.lifecycle in ACTIVE_LIFECYCLE | {RECEIVED}:
                previous = latest.get(record.source_key)
                if previous is None or record.sequence > previous.sequence:
                    latest[record.source_key] = record
        refreshed = 0
        for record in latest.values():
            card = cards.get(relay_agent_id(record.source_task_id))
            if (not isinstance(card, dict) or card.get("provider") != "codex"
                    or card.get("project") != "Relay Return"
                    or card.get("session_id") != relay_session_id(record.source_task_id)):
                continue
            navigation = card.get("navigation")
            if (isinstance(navigation, dict) and navigation.get("kind") == "task"
                    and navigation.get("target") == record.source_task_id):
                continue
            last_sequence = card.get("last_sequence")
            if type(last_sequence) is not int or last_sequence > record.sequence:
                continue
            with self._journal._lock:
                source = self._journal._get_journal(record.source_key)
                pending_dir = outbox_dir() / source.source_key
                if source.status_outbox or any(pending_dir.glob("*.json")):
                    continue
                if self._journal.refresh_presentation(record.job_id, record.sequence) is not None:
                    refreshed += 1
        if refreshed:
            self.publish_pending()
        return refreshed

    def _notify(self, record):
        self.publish_pending()
        if self._on_state_change is not None:
            self._on_state_change(record)

    def _transition(self, record, state, **evidence):
        result = self._journal.transition(record.job_id, state, **evidence)
        if result is None:
            raise RuntimeError("invalid_return_transition")
        self._notify(result)
        return result

    def intake_return(self, provider, source_task_id, completion_id,
                      binding_generation, **kwargs):
        with self._journal._lock:
            record = self._journal.intake(provider, source_task_id, completion_id,
                                          binding_generation, **kwargs)
            self._notify(record)
            if record.lifecycle == RECEIVED:
                self._transition(record, WAITING)
            return record

    def _claim(self, record):
        with self._journal._lock:
            if self._providers is not None:
                if not self._providers.validate(record) or not self._providers.claim(record):
                    self._transition(record, FAILED, error_class="stale_binding")
                    self._journal.mark_bookkeeping(record.job_id, closed=True)
                    return False
            self._journal.mark_bookkeeping(record.job_id, claimed=True)
            return True

    def try_launch(self, provider, source_task_id, prompt_builder, workspace,
                   codex_thread_id):
        from relay_runner import RunEvidence
        with self._journal.get_source_lock(source_task_id):
            active = self._journal.get_active_for_source(source_task_id)
            if any(r.lifecycle in {LAUNCHING, RUNNING} for r in active):
                return None
            record = next((r for r in active if r.lifecycle in {RECEIVED, WAITING}), None)
            if record is None:
                return None
            if record.lifecycle == RECEIVED:
                if self._coalesced_queue:
                    self._coalesced_record_update(record, WAITING)
                else:
                    self._transition(record, WAITING)
            if not (self._coalesced_claim(record) if self._coalesced_queue else self._claim(record)):
                return record
            if provider in self._monitor_pickup_providers:
                if self._coalesced_queue:
                    # Enrollment/submission belongs only to fresh process_event
                    # admission or a returned source-terminal delta plan. A drain
                    # or startup call cannot enroll/replay historical receipts.
                    return self._coalesced_manual(record)
                # Optional owner queue transport is restricted to a fresh,
                # claimed provider receipt. Historical manual jobs stay terminal.
                executable = (self._queue_config(source_task_id)
                              if provider in QUEUE_RETURN_PROVIDERS else None)
                if executable is not None:
                    return self._queue_return(record, source_task_id, prompt_builder, executable)
                # A Desktop-owned Codex task can retain its writer for the app
                # lifetime. Starting a second app-server status probe and a
                # headless `codex exec resume` cannot prove or share that
                # ownership; it only adds avoidable App Server work. Preserve
                # the exact claimed receipt for an explicit in-task pickup and
                # close this dispatcher job without claiming in-chat delivery.
                record = self._transition(
                    record,
                    FINISHED,
                    terminal_evidence="monitor_pickup_ready",
                )
                self._journal.mark_bookkeeping(record.job_id, closed=True)
                return record
            if self._status_probe(source_task_id) != "idle":
                return None
            # Revalidate after the status read: a transfer may happen during it.
            if self._providers is not None and not self._providers.validate(record):
                self._transition(record, FAILED, error_class="stale_binding")
                self._journal.mark_bookkeeping(record.job_id, closed=True)
                return record
            prefix = self._command_prefix or _find_codex_command()
            prompt = prompt_builder(record)
            self._transition(record, LAUNCHING)
            def started(turn_id):
                self._transition(record, RUNNING, turn_id=turn_id,
                                 turn_started_at=datetime.now(timezone.utc).isoformat())
            try:
                evidence = self._runner(
                    [*prefix, "exec", "resume", "--json", codex_thread_id, prompt],
                    workspace, started)
            except Exception:
                # Injected runner or callback can fail after spawning. Never retry.
                evidence = RunEvidence(error_class="runner_exception")
            if not isinstance(evidence, RunEvidence):
                evidence = RunEvidence(error_class="invalid_runner_evidence")
            if (evidence.started and evidence.terminal_phase == "completed"
                    and evidence.exit_code == 0 and evidence.error_class is None):
                self._transition(record, FINISHED, exit_code=0,
                                 terminal_evidence="completed")
                if self._providers is None or self._providers.complete(record):
                    self._journal.mark_bookkeeping(record.job_id, closed=True)
            elif not evidence.started and evidence.unstarted_busy:
                # Exact structured no-start ownership conflict. A persisted idle
                # snapshot can coexist with Desktop ownership; keep the receipt.
                self._transition(record, WAITING, exit_code=evidence.exit_code,
                                 error_class="unstarted_busy")
            elif (evidence.error_class == "spawn_failed"
                  or (evidence.started and evidence.terminal_phase in {"failed", "cancelled"})):
                self._transition(record, FAILED, exit_code=evidence.exit_code,
                                 error_class=evidence.error_class or "turn_failed",
                                 terminal_evidence=evidence.terminal_phase)
            else:
                self._transition(record, UNCERTAIN, exit_code=evidence.exit_code,
                                 error_class=evidence.error_class or "missing_terminal_evidence")
            return record

    def _queue_return(self, record, source_task_id, prompt_builder, executable):
        from desktop_queue import QueueEvidence
        # The submission source is always the exact bound parent. Only an
        # OpenCode receipt repeats that UUID as its own thread; a Codex target
        # stays distinct and is checked against the current provider binding by
        # validate(), which also re-verifies target, generation and receipt.
        if (record.provider not in QUEUE_RETURN_PROVIDERS
                or record.source_task_id != source_task_id
                or (record.provider == "opencode"
                    and record.codex_thread_id != source_task_id)
                or self._providers is None or not self._providers.validate(record)):
            self._transition(record, FAILED, error_class="stale_binding")
            self._journal.mark_bookkeeping(record.job_id, closed=True)
            return record
        try:
            prompt = prompt_builder(record)
        except Exception:
            self._transition(record, FAILED, error_class="stale_binding")
            self._journal.mark_bookkeeping(record.job_id, closed=True)
            return record
        if not self._providers.validate(record):
            self._transition(record, FAILED, error_class="stale_binding")
            self._journal.mark_bookkeeping(record.job_id, closed=True)
            return record
        # WAL precedes the only submission. Exceptions after possible acceptance
        # leave a launching/uncertain receipt, never a retryable waiting job.
        self._transition(record, LAUNCHING, delivery_transport="desktop_queue")
        # WAL publication can run callbacks/network IO. Ownership and an explicit
        # user pause must still be current at the actual submission boundary.
        if not self._providers.validate(record):
            self._transition(record, FAILED, error_class="stale_binding")
            self._journal.mark_bookkeeping(record.job_id, closed=True)
            return record
        if self._queue_config(source_task_id) != executable:
            self._transition(record, FINISHED, error_class="queue_admission_changed",
                             terminal_evidence="monitor_pickup_ready")
            self._journal.mark_bookkeeping(record.job_id, closed=True)
            return record
        try:
            evidence = self._queue_runner(executable, source_task_id, prompt, record.workspace)
        except Exception:
            evidence = QueueEvidence(error_class="runner_exception", spawned=True)
        if not isinstance(evidence, QueueEvidence):
            evidence = QueueEvidence(error_class="invalid_runner_evidence", spawned=True)
        if (evidence.accepted and evidence.queue_message_id is not None
                and evidence.exit_code == 0 and evidence.error_class is None):
            self._transition(record, FINISHED, exit_code=0,
                             terminal_evidence="desktop_queue_accepted",
                             queue_message_id=evidence.queue_message_id)
            if self._providers.complete(record):
                self._journal.mark_bookkeeping(record.job_id, closed=True)
        elif evidence.error_class == "spawn_failed" and not evidence.spawned:
            self._transition(record, FINISHED, error_class="spawn_failed",
                             terminal_evidence="monitor_pickup_ready")
            self._journal.mark_bookkeeping(record.job_id, closed=True)
        else:
            self._transition(record, UNCERTAIN, exit_code=evidence.exit_code,
                             error_class=evidence.error_class or "missing_queue_receipt")
        return record

    def drain_on_terminal(self, provider, source_task_id, prompt_builder, workspace,
                          codex_thread_id):
        results = []
        while True:
            record = self.try_launch(provider, source_task_id,
                                     lambda r: prompt_builder([r]), workspace, codex_thread_id)
            if record is None:
                break
            results.append(record)
            if record.lifecycle in {WAITING, UNCERTAIN}:
                break
        return results

    def reconcile_startup(self, source_task_id):
        result = self._journal.reconcile_startup(source_task_id)
        self.publish_pending()
        return result

    def recover(self):
        records = self._journal.all_records()
        if not self._recovered:
            self._journal.startup_scan()
            self._recovered = True
        # Close finished-but-not-delivered crash window without running a model.
        for record in records:
            if record.lifecycle == FINISHED and not record.bookkeeping_closed:
                if self._coalesced_queue and record.terminal_evidence == "monitor_pickup_ready":
                    continue
                if self._providers is not None and self._providers.complete(record):
                    if self._coalesced_queue:
                        self._coalesced_bookkeeping(record, closed=True)
                    else:
                        self._journal.mark_bookkeeping(record.job_id, closed=True)
        self.publish_pending()
        return sorted({r.source_task_id for r in records
                       if r.lifecycle in {RECEIVED, WAITING}})

    def drain_source(self, source_task_id):
        lock = self._journal.get_source_lock(source_task_id)
        with self._journal._lock:
            if not lock.acquire(blocking=False):
                self._wake_requested.add(source_task_id)
                return "waiting"
        released = False
        try:
            last = None
            while True:
                with self._journal._lock:
                    self._wake_requested.discard(source_task_id)
                    pending = self._journal.get_active_for_source(source_task_id)
                    next_record = next((r for r in pending if r.lifecycle in {RECEIVED, WAITING}), None)
                    if next_record is None:
                        lock.release()
                        released = True
                        break
                last = self.try_launch(next_record.provider, source_task_id,
                                       self._providers.prompt, next_record.workspace,
                                       source_task_id)
                if last is None or last.lifecycle in {WAITING, UNCERTAIN}:
                    with self._journal._lock:
                        if source_task_id in self._wake_requested:
                            continue
                        lock.release()
                        released = True
                        break
            if last is not None and last.lifecycle == FINISHED:
                if last.terminal_evidence == "monitor_pickup_ready":
                    return "pickup_ready"
                if last.terminal_evidence == "desktop_queue_accepted":
                    return "queued"
                return "resumed"
            if last is not None and last.lifecycle in {FAILED, UNCERTAIN}:
                return "failed"
            return "waiting" if pending else "none"
        finally:
            if not released:
                with self._journal._lock:
                    lock.release()

    def process_event(self, event):
        if not isinstance(event, dict):
            return "invalid"
        if self._coalesced_queue:
            return self._process_coalesced_event(event)
        # Source terminal is an event-driven drain signal even when not a child receipt.
        for source in {r.source_task_id for r in self._journal.all_records()
                       if r.lifecycle in {RECEIVED, WAITING}}:
            if self._providers.source_matches_event(source, event):
                self.drain_source(source)
        route = self._providers.lookup_event(event)
        if route is None:
            return "unrouted"
        with self._journal._lock:
            record = self.intake_return(**route)
            if record.lifecycle in TERMINAL_LIFECYCLE:
                return "stale"
            # WAL -> provider claim -> claimed marker under the journal transaction lock.
            if not self._claim(record):
                return "stale"
        return self.drain_source(record.source_task_id)


def _status_publisher(event):
    import opencode_relay
    endpoint, secret = opencode_relay._petcrew_discover()
    opencode_relay._send_result_ready(event, endpoint, secret)
    return 202, ""


_PRODUCTION_DISPATCHER = None


def production_dispatcher():
    global _PRODUCTION_DISPATCHER
    from desktop_queue import wake_native_thread
    from desktop_notice_witness import finished_notice_visible
    import relay_providers
    journal = get_journal()
    if _PRODUCTION_DISPATCHER is None or _PRODUCTION_DISPATCHER._journal is not journal:
        codex_home = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex")
        sqlite_home = os.environ.get("CODEX_SQLITE_HOME")
        use_local_history = not sqlite_home or Path(sqlite_home).absolute() == codex_home.absolute()
        _PRODUCTION_DISPATCHER = ReturnDispatcher(
            journal,
            providers=relay_providers,
            publisher=_status_publisher,
            monitor_pickup_providers=set(QUEUE_RETURN_PROVIDERS),
            coalesced_queue=True,
            queue_wake=wake_native_thread,
            delivery_witness=(lambda source, prompt: finished_notice_visible(codex_home, source, prompt))
            if use_local_history else None,
        )
    return _PRODUCTION_DISPATCHER


def _find_codex_command() -> list[str]:
    import shutil

    command = shutil.which("codex")
    if not command:
        raise RuntimeError("standalone Codex CLI is not available in PATH")
    path = Path(command)
    if os.name == "nt" and path.suffix.lower() in {".cmd", ".bat"}:
        comspec = os.environ.get("COMSPEC") or str(
            Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32" / "cmd.exe"
        )
        return [comspec, "/d", "/s", "/c", str(path)]
    return [command]


def relay_agent_id(source_task_id: str) -> str:
    digest = hashlib.sha256(source_task_id.encode("utf-8")).hexdigest()
    return f"relay:{digest}"


def relay_session_id(source_task_id: str) -> str:
    digest = hashlib.sha256(source_task_id.encode("utf-8")).hexdigest()
    return f"session:{digest}"


def visible_state(lifecycle: str, provider: str = "codex") -> tuple[str, str]:
    if lifecycle == FAILED:
        return "failed", FAILED_LABEL
    if lifecycle == UNCERTAIN:
        return "failed", UNCERTAIN_LABEL
    phase, label = VISIBLE_MAP.get(lifecycle, ("queued", lifecycle))
    return phase, label.replace("<provider>", provider)
