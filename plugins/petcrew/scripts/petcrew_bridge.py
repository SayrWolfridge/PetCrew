"""Best-effort sanitized bridge from Codex hooks/MCP to the local PetCrew hub."""

from __future__ import annotations

import hashlib
from contextlib import contextmanager
import json
import os
import secrets
import socket
from pathlib import Path
import sys
import threading
import time
from datetime import datetime, timezone
from typing import Any, Callable, TextIO
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode, urlparse
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener, urlopen
import uuid


PROTOCOL_VERSION = "1.0"
APP_DATA_FOLDER = "app.petcrew.overlay"
HTTP_TIMEOUT_SECONDS = 0.25
RESOLUTION_TIMEOUT_SECONDS = 0.75
MAX_HOOK_BYTES = 1_000_000
MAX_RUNTIME_BYTES = 8_192
MAX_SECRET_BYTES = 256
MAX_REGISTRY_EVENT_BYTES = 64 * 1024
REGISTRY_FOLDER = "agent-registry"
NATIVE_DIAGNOSTIC_LOG = "native-start-diagnostics.jsonl"
NATIVE_DIAGNOSTIC_LOCK = "native-start-diagnostics.lock"
MAX_NATIVE_DIAGNOSTIC_LOG_BYTES = 64 * 1024
MAX_NATIVE_DIAGNOSTIC_LINE_BYTES = 1_024
MAX_NATIVE_DIAGNOSTIC_ELAPSED_MS = 2_000
TOOL_NAME = "petcrew_report_status"
RESOLVE_INPUT_TOOL_NAME = "petcrew_resolve_answered_inputs"
MAX_RESOLUTION_ITEMS = 64
MAX_CORE_RESPONSE_BYTES = 64 * 1024
MAX_RESOLUTION_REQUEST_BYTES = 32 * 1024

_native_diagnostic_lock = threading.Lock()
_sequence_lock = threading.Lock()
_registry_thread_lock = threading.Lock()
_last_sequence = 0
_mcp_instance = uuid.uuid4().hex
_mcp_session_id = f"mcp:{_mcp_instance}"
_mcp_root_agent_id = "root"

_SENSITIVE_MARKERS = (
    "bearer ",
    "password=",
    "password:",
    "api_key=",
    "apikey=",
    "access_token=",
    "secret=",
    "sk-",
)


def next_sequence() -> int:
    global _last_sequence
    with _sequence_lock:
        candidate = time.time_ns()
        _last_sequence = max(candidate, _last_sequence + 1)
        return _last_sequence


def occurred_at() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def _contains_sensitive_marker(value: str) -> bool:
    lower = value.lower()
    return any(marker in lower for marker in _SENSITIVE_MARKERS)


def clean_text(value: Any, fallback: str, limit: int) -> str:
    if not isinstance(value, str):
        return fallback
    cleaned = " ".join(value.split())
    if not cleaned or _contains_sensitive_marker(cleaned):
        return fallback
    return cleaned[:limit]


def stable_id(value: Any, prefix: str) -> str:
    if not isinstance(value, str):
        return ""
    cleaned = value.strip()
    if not cleaned or _contains_sensitive_marker(cleaned):
        return ""
    candidate = f"{prefix}{cleaned}"
    if len(candidate) <= 300:
        return candidate
    digest = hashlib.sha256(cleaned.encode("utf-8")).hexdigest()
    return f"{prefix}{digest}"


def opaque_id(value: Any, prefix: str) -> str:
    if not isinstance(value, str):
        return ""
    cleaned = value.strip()
    if not cleaned or _contains_sensitive_marker(cleaned):
        return ""
    digest = hashlib.sha256(cleaned.encode("utf-8")).hexdigest()
    return f"{prefix}{digest}"


def project_from_hook(data: dict[str, Any]) -> dict[str, Any] | None:
    cwd = data.get("cwd")
    if not isinstance(cwd, str) or not cwd.strip() or len(cwd) > 4_096:
        return None
    if _contains_sensitive_marker(cwd):
        return None
    normalized = os.path.normcase(os.path.normpath(cwd.strip()))
    name = clean_text(os.path.basename(normalized), "Проект", 120)
    digest = hashlib.sha256(normalized.encode("utf-8")).hexdigest()
    return {"id": f"project:{digest}", "name": name, "path": None}


def _runtime_data_dir(override: Path | None = None) -> Path | None:
    if override is not None:
        return override
    explicit = os.environ.get("PETCREW_DATA_DIR")
    if explicit:
        return Path(explicit)
    local_app_data = os.environ.get("LOCALAPPDATA")
    if not local_app_data:
        return None
    return Path(local_app_data) / APP_DATA_FOLDER


def discover_connection(data_dir: Path | None = None) -> tuple[str, str] | None:
    root = _runtime_data_dir(data_dir)
    if root is None:
        return None
    runtime_path = root / "hub-runtime.json"
    try:
        if runtime_path.stat().st_size > MAX_RUNTIME_BYTES:
            return None
        descriptor = json.loads(runtime_path.read_text(encoding="utf-8"))
        if not isinstance(descriptor, dict) or descriptor.get("protocol_version") != PROTOCOL_VERSION:
            return None
        endpoint = descriptor.get("endpoint")
        secret_file = descriptor.get("secret_file")
        if not isinstance(endpoint, str) or not isinstance(secret_file, str):
            return None
        parsed = urlparse(endpoint)
        if (
            parsed.scheme != "http"
            or parsed.hostname not in {"127.0.0.1", "localhost", "::1"}
            or parsed.port is None
            or parsed.username is not None
            or parsed.password is not None
            or parsed.query
            or parsed.fragment
            or parsed.path not in {"", "/"}
        ):
            return None
        root_resolved = root.resolve()
        secret_path = Path(secret_file).resolve()
        if not secret_path.is_relative_to(root_resolved):
            return None
        if secret_path.stat().st_size > MAX_SECRET_BYTES:
            return None
        token = secret_path.read_text(encoding="utf-8").strip()
        if len(token) != 64 or any(character not in "0123456789abcdefABCDEF" for character in token):
            return None
        return endpoint.rstrip("/"), token
    except (OSError, ValueError, json.JSONDecodeError):
        return None


def post_event(
    event: dict[str, Any],
    data_dir: Path | None = None,
    timeout: float = HTTP_TIMEOUT_SECONDS,
) -> bool:
    connection = discover_connection(data_dir)
    if connection is None:
        return False
    endpoint, token = connection
    try:
        body = json.dumps(event, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        request = Request(
            f"{endpoint}/v1/events",
            data=body,
            method="POST",
            headers={
                "Authorization": f"Bearer {token}",
                "Content-Type": "application/json",
            },
        )
        with urlopen(request, timeout=timeout) as response:
            return response.status == 202
    except Exception:
        return False


@contextmanager
def _registry_write_lock(target: Path, timeout: float = 0.1):
    """Bounded shared lock for normal hooks and conditional status snapshots."""
    acquired = _registry_thread_lock.acquire(timeout=timeout)
    handle = None
    locked = False
    try:
        if acquired:
            handle = target.with_suffix('.lock').open('a+b')
            if handle.tell() == 0:
                handle.write(b'\0')
                handle.flush()
            deadline = time.monotonic() + timeout
            while True:
                try:
                    handle.seek(0)
                    if os.name == 'nt':
                        import msvcrt
                        msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
                    else:
                        import fcntl
                        fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                    locked = True
                    break
                except OSError:
                    if time.monotonic() >= deadline:
                        break
                    time.sleep(0.005)
        yield locked
    finally:
        if handle is not None:
            if locked:
                handle.seek(0)
                if os.name == 'nt':
                    import msvcrt
                    msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
                else:
                    import fcntl
                    fcntl.flock(handle.fileno(), fcntl.LOCK_UN)
            handle.close()
        if acquired:
            _registry_thread_lock.release()


def persist_registry_event(
    event: dict[str, Any], data_dir: Path | None = None, *, expected_event_id: str | None = None
) -> bool:
    root = _runtime_data_dir(data_dir)
    if root is None:
        return False
    try:
        provider = event.get("provider")
        session_id = event.get("session_id")
        agent_id = event.get("agent_id")
        if not all(isinstance(value, str) and value for value in (provider, session_id, agent_id)):
            return False
        body = json.dumps(event, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        if len(body) > MAX_REGISTRY_EVENT_BYTES:
            return False
        registry = root / REGISTRY_FOLDER
        registry.mkdir(parents=True, exist_ok=True)
        key = "\0".join((provider, session_id, agent_id))
        filename = hashlib.sha256(key.encode("utf-8")).hexdigest() + ".json"
        target = registry / filename
        temporary = registry / f".{filename}.{os.getpid()}.{uuid.uuid4().hex}.tmp"
        try:
            with _registry_write_lock(target) as locked:
                if not locked:
                    return False
                if expected_event_id is not None:
                    if not target.is_file() or target.stat().st_size > MAX_REGISTRY_EVENT_BYTES:
                        return False
                    current = json.loads(target.read_text(encoding='utf-8'))
                    if not isinstance(current, dict) or current.get('event_id') != expected_event_id:
                        return False
                temporary.write_bytes(body)
                os.replace(temporary, target)
        finally:
            try:
                temporary.unlink(missing_ok=True)
            except OSError:
                pass
        return True
    except (OSError, TypeError, ValueError):
        return False


def persist_native_start_diagnostic(
    diagnostic: dict[str, Any], data_dir: Path | None = None
) -> bool:
    """Append one privacy-safe line while keeping the local log within its fixed cap."""
    if not _valid_native_start_diagnostic(diagnostic):
        return False
    root = _runtime_data_dir(data_dir)
    if root is None:
        return False
    try:
        line = json.dumps(diagnostic, separators=(",", ":"), sort_keys=True).encode("utf-8") + b"\n"
        if len(line) > MAX_NATIVE_DIAGNOSTIC_LINE_BYTES:
            return False
        root.mkdir(parents=True, exist_ok=True)
        lock_path = root / NATIVE_DIAGNOSTIC_LOCK
        log_path = root / NATIVE_DIAGNOSTIC_LOG
        if not _native_diagnostic_lock.acquire(blocking=False):
            return False
        try:
            with lock_path.open("a+b") as lock_file:
                lock_file.seek(0, os.SEEK_END)
                if lock_file.tell() == 0:
                    lock_file.write(b"\0")
                    lock_file.flush()
                lock_file.seek(0)
                try:
                    import msvcrt

                    msvcrt.locking(lock_file.fileno(), msvcrt.LK_NBLCK, 1)
                except OSError:
                    return False
                try:
                    current_size = log_path.stat().st_size if log_path.exists() else 0
                    if current_size + len(line) > MAX_NATIVE_DIAGNOSTIC_LOG_BYTES:
                        return False
                    with log_path.open("ab") as log_file:
                        log_file.write(line)
                        log_file.flush()
                    return True
                finally:
                    lock_file.seek(0)
                    msvcrt.locking(lock_file.fileno(), msvcrt.LK_UNLCK, 1)
        finally:
            _native_diagnostic_lock.release()
    except (OSError, TypeError, ValueError, ImportError):
        return False


def make_event(
    session_id: str,
    agent_id: str,
    event_type: str,
    payload: dict[str, Any],
    parent_agent_id: str | None = None,
) -> dict[str, Any]:
    return {
        "protocol_version": PROTOCOL_VERSION,
        "event_id": str(uuid.uuid4()),
        "sequence": next_sequence(),
        "occurred_at": occurred_at(),
        "provider": "codex",
        "session_id": session_id,
        "agent_id": agent_id,
        "parent_agent_id": parent_agent_id,
        "event_type": event_type,
        "payload": payload,
    }


def _result(summary: str, outcome: str) -> dict[str, Any]:
    return {
        "summary": summary,
        "outcome": outcome,
        "completed_at": occurred_at(),
        "unread": True,
    }


def _attention(kind: str, summary: str) -> dict[str, Any]:
    return {"kind": kind, "summary": summary, "requested_at": occurred_at()}


def _plan_progress(tool_input: Any) -> dict[str, Any] | None:
    if not isinstance(tool_input, dict):
        return None
    plan = tool_input.get("plan")
    if not isinstance(plan, list) or not plan or len(plan) > 100:
        return None
    statuses = []
    for item in plan:
        if not isinstance(item, dict):
            return None
        status = item.get("status")
        if status not in {"pending", "in_progress", "completed"}:
            return None
        statuses.append(status)
    completed = statuses.count("completed")
    return {
        "kind": "steps",
        "current": completed,
        "total": len(statuses),
        "label": f"План: {completed} из {len(statuses)}",
        "source": "explicit",
    }


def _hook_payload(
    project: dict[str, Any] | None,
    task: dict[str, Any],
    phase: str,
    current_action: str,
    **extra: Any,
) -> dict[str, Any]:
    payload: dict[str, Any] = {
        "task": task,
        "phase": phase,
        "current_action": current_action,
        **extra,
    }
    if project is not None:
        payload["project"] = project
    return payload


def event_from_hook(data: Any) -> dict[str, Any] | None:
    if not isinstance(data, dict):
        return None
    event_name = data.get("hook_event_name")
    if event_name == "SessionStart":
        return None
    session_id = opaque_id(data.get("session_id"), "session:")
    turn_id = opaque_id(data.get("turn_id"), "turn:")
    if not session_id or not turn_id:
        return None
    if event_name in {"Stop", "SubagentStop"} and data.get("stop_hook_active") is True:
        return None

    root_task = {"title": "Задача Codex", "detail": None}
    child_task = {"title": "Помощник Codex", "detail": None}
    project = project_from_hook(data)

    if event_name == "UserPromptSubmit":
        return make_event(
            session_id,
            turn_id,
            "agent.started",
            _hook_payload(project, root_task, "working", "Начал задачу"),
        )
    if event_name == "PreToolUse":
        tool_name = data.get("tool_name")
        normalized_tool = tool_name.strip().lower() if isinstance(tool_name, str) else ""
        if normalized_tool in {"update_plan", "functions.update_plan"}:
            progress = _plan_progress(data.get("tool_input"))
            if progress is not None:
                return make_event(
                    session_id,
                    turn_id,
                    "agent.progress",
                    _hook_payload(
                        project,
                        root_task,
                        "working",
                        "Выполняет план",
                        progress=progress,
                    ),
                )
            return None
        if normalized_tool in {
            "request_user_input",
            "functions.request_user_input",
        }:
            summary = "Ждёт выбора"
            return make_event(
                session_id,
                turn_id,
                "agent.attention_requested",
                _hook_payload(
                    project,
                    root_task,
                    "waiting_input",
                    summary,
                    attention=_attention("input", summary),
                ),
            )
        return None
    if event_name == "PostToolUse":
        tool_name = data.get("tool_name")
        normalized_tool = tool_name.strip().lower() if isinstance(tool_name, str) else ""
        if normalized_tool not in {
            "request_user_input",
            "functions.request_user_input",
        }:
            return None
        return make_event(
            session_id,
            turn_id,
            "agent.activity",
            _hook_payload(project, root_task, "working", "Продолжает работу"),
        )
    if event_name == "PermissionRequest":
        summary = "Ждёт подтверждения"
        return make_event(
            session_id,
            turn_id,
            "agent.attention_requested",
            _hook_payload(
                project,
                root_task,
                "waiting_approval",
                summary,
                attention=_attention("approval", summary),
            ),
        )
    if event_name in {"SubagentStart", "SubagentStop"}:
        child_id = opaque_id(data.get("agent_id", data.get("agentId")), "agent:")
        if not child_id:
            return None
        if event_name == "SubagentStart":
            return make_event(
                session_id,
                child_id,
                "agent.started",
                _hook_payload(project, child_task, "working", "Подключился к задаче"),
                parent_agent_id=turn_id,
            )
        summary = "Закончил свою часть"
        return make_event(
            session_id,
            child_id,
            "agent.completed",
            _hook_payload(
                project,
                child_task,
                "completed",
                summary,
                result=_result(summary, "success"),
            ),
            parent_agent_id=turn_id,
        )
    if event_name == "Stop":
        summary = "Задача завершена"
        return make_event(
            session_id,
            turn_id,
            "agent.completed",
            _hook_payload(
                project,
                root_task,
                "completed",
                summary,
                result=_result(summary, "success"),
            ),
        )
    return None


_REPORT_STATUSES = {
    "started",
    "working",
    "progress",
    "waiting_input",
    "waiting_approval",
    "blocked",
    "completed",
    "failed",
    "cancelled",
}

_REPORT_FIELDS = {
    "status",
    "task_title",
    "action",
    "progress_label",
    "current",
    "total",
    "summary",
    "session_id",
    "agent_id",
    "parent_agent_id",
}


def event_from_report(arguments: Any) -> dict[str, Any]:
    if not isinstance(arguments, dict):
        raise ValueError("arguments must be an object")
    if set(arguments) - _REPORT_FIELDS:
        raise ValueError("unsupported fields")
    status = arguments.get("status")
    if status not in _REPORT_STATUSES:
        raise ValueError("invalid status")
    raw_title = arguments.get("task_title")
    if not isinstance(raw_title, str) or not raw_title.strip():
        raise ValueError("task_title is required")
    task_title = clean_text(raw_title, "Задача Codex", 120)
    action = clean_text(arguments.get("action"), "", 160)
    label = clean_text(arguments.get("progress_label"), action, 160)
    summary = clean_text(arguments.get("summary"), "", 500)

    session_id = stable_id(arguments.get("session_id"), "") or _mcp_session_id
    agent_id = stable_id(arguments.get("agent_id"), "") or _mcp_root_agent_id
    parent_agent_id = stable_id(arguments.get("parent_agent_id"), "") or None
    if parent_agent_id == agent_id:
        raise ValueError("parent_agent_id must differ from agent_id")

    current = arguments.get("current")
    total = arguments.get("total")
    if (current is None) != (total is None):
        raise ValueError("current and total must be supplied together")
    progress: dict[str, Any] | None = None
    if current is not None:
        if type(current) is not int or type(total) is not int:
            raise ValueError("current and total must be integers")
        if total <= 0 or current < 0 or current > total:
            raise ValueError("invalid progress range")
        progress = {
            "kind": "steps",
            "current": current,
            "total": total,
            "label": label or f"Шаг {current} из {total}",
            "source": "explicit",
        }
    elif status == "progress":
        progress = {
            "kind": "indeterminate",
            "current": None,
            "total": None,
            "label": label or "Продолжает работу",
            "source": "unavailable",
        }

    event_type = "agent.activity"
    phase = "working"
    if status == "started":
        event_type = "agent.started"
        action = action or "Начал задачу"
    elif status == "progress":
        event_type = "agent.progress"
        action = action or label or "Продолжает работу"
    elif status == "working":
        action = action or "Продолжает работу"
    elif status in {"waiting_input", "waiting_approval", "blocked"}:
        event_type = "agent.attention_requested"
        phase = status
        default_summary = {
            "waiting_input": "Ждёт ответа",
            "waiting_approval": "Ждёт подтверждения",
            "blocked": "Работа заблокирована",
        }[status]
        summary = summary or action or default_summary
        action = action or summary
    elif status in {"completed", "failed", "cancelled"}:
        event_type = {
            "completed": "agent.completed",
            "failed": "agent.failed",
            "cancelled": "agent.cancelled",
        }[status]
        phase = status
        default_summary = {
            "completed": "Задача завершена",
            "failed": "Задача завершилась с ошибкой",
            "cancelled": "Задача отменена",
        }[status]
        summary = summary or action or default_summary
        action = action or summary

    payload: dict[str, Any] = {
        "task": {"title": task_title, "detail": None},
        "phase": phase,
        "current_action": action,
    }
    if progress is not None:
        payload["progress"] = progress
    if status in {"waiting_input", "waiting_approval", "blocked"}:
        attention_kind = {
            "waiting_input": "input",
            "waiting_approval": "approval",
            "blocked": "blocked",
        }[status]
        payload["attention"] = _attention(attention_kind, summary or action)
    if status in {"completed", "failed", "cancelled"}:
        outcome = {"completed": "success", "failed": "failure", "cancelled": "cancelled"}[status]
        payload["result"] = _result(summary, outcome)

    return make_event(session_id, agent_id, event_type, payload, parent_agent_id)


class _ResolutionError(Exception):
    def __init__(self, code: str):
        super().__init__(code)
        self.code = code


class _NoRedirectHandler(HTTPRedirectHandler):
    def redirect_request(self, request, response, code, message, headers, new_url):
        return None


def _open_core_request(request: Request, timeout: float):
    opener = build_opener(ProxyHandler({}), _NoRedirectHandler())
    return opener.open(request, timeout=timeout)


def _validate_resolution_arguments(arguments: Any) -> tuple[str, list[dict[str, Any]], str]:
    if not isinstance(arguments, dict) or set(arguments) != {"thread_id", "items", "evidence_digest"}:
        raise ValueError("invalid_arguments")
    thread_id = arguments.get("thread_id")
    if (not isinstance(thread_id, str) or not thread_id or len(thread_id.encode("utf-8")) > 512
            or thread_id.strip() != thread_id or any(ord(char) < 32 for char in thread_id)
            or _contains_sensitive_marker(thread_id)):
        raise ValueError("invalid_thread_id")
    raw_items = arguments.get("items")
    if not isinstance(raw_items, list) or not 1 <= len(raw_items) <= MAX_RESOLUTION_ITEMS:
        raise ValueError("invalid_items")
    items: list[dict[str, Any]] = []
    seen: set[tuple[str, int]] = set()
    for raw in raw_items:
        if not isinstance(raw, dict) or set(raw) != {"call_id", "index"}:
            raise ValueError("invalid_item")
        call_id = raw.get("call_id")
        index = raw.get("index")
        if (not isinstance(call_id, str) or not call_id or len(call_id.encode("utf-8")) > 256
                or call_id.strip() != call_id or any(ord(char) < 32 for char in call_id)
                or _contains_sensitive_marker(call_id)):
            raise ValueError("invalid_call_id")
        if type(index) is not int or not 0 <= index < 32:
            raise ValueError("invalid_index")
        identity = (call_id, index)
        if identity in seen:
            raise ValueError("duplicate_item")
        seen.add(identity)
        items.append({"call_id": call_id, "index": index})
    digest = arguments.get("evidence_digest")
    if (not isinstance(digest, str) or len(digest) != 64
            or any(char not in "0123456789abcdefABCDEF" for char in digest)):
        raise ValueError("invalid_evidence_digest")
    return thread_id, items, digest.lower()


def _core_json_request(
    endpoint: str,
    token: str,
    path: str,
    method: str,
    payload: dict[str, Any] | None,
    timeout: float,
) -> dict[str, Any]:
    body = None if payload is None else json.dumps(payload, separators=(",", ":")).encode("utf-8")
    if body is not None and len(body) > MAX_RESOLUTION_REQUEST_BYTES:
        raise _ResolutionError("request_too_large")
    headers = {"Authorization": f"Bearer {token}", "Accept": "application/json"}
    if body is not None:
        headers["Content-Type"] = "application/json"
    request = Request(endpoint + path, data=body, method=method, headers=headers)
    try:
        with _open_core_request(request, timeout=timeout) as response:
            if response.status not in {200, 201}:
                raise _ResolutionError("core_http_error")
            raw = response.read(MAX_CORE_RESPONSE_BYTES + 1)
    except HTTPError as error:
        if error.code == 401:
            raise _ResolutionError("unauthorized") from None
        if error.code == 409:
            raise _ResolutionError("conflict") from None
        if error.code >= 500:
            raise _ResolutionError("core_storage_error") from None
        raise _ResolutionError("core_http_error") from None
    except (URLError, TimeoutError, socket.timeout, OSError):
        raise _ResolutionError("network_error") from None
    if len(raw) > MAX_CORE_RESPONSE_BYTES:
        raise _ResolutionError("response_too_large")
    try:
        result = json.loads(raw)
    except (json.JSONDecodeError, UnicodeDecodeError):
        raise _ResolutionError("invalid_core_response") from None
    if not isinstance(result, dict):
        raise _ResolutionError("invalid_core_response")
    return result


def resolve_answered_inputs(
    arguments: Any,
    *,
    data_dir: Path | None = None,
    timeout: float = RESOLUTION_TIMEOUT_SECONDS,
) -> dict[str, Any]:
    thread_id = arguments.get("thread_id") if isinstance(arguments, dict) and isinstance(arguments.get("thread_id"), str) else None
    try:
        thread_id, items, evidence_digest = _validate_resolution_arguments(arguments)
        connection = discover_connection(data_dir)
        if connection is None:
            raise _ResolutionError("connection_unavailable")
        endpoint, token = connection
        query = urlencode({"thread_id": thread_id})
        preview = _core_json_request(endpoint, token, f"/v1/input-attention?{query}", "GET", None, timeout)
        generation = preview.get("generation")
        if (preview.get("thread_id") != thread_id or not isinstance(generation, str)
                or len(generation) != 64 or any(char not in "0123456789abcdefABCDEF" for char in generation)):
            raise _ResolutionError("invalid_core_response")
        pending_raw = preview.get("pending")
        archived_raw = preview.get("archived")
        if not isinstance(pending_raw, list) or not isinstance(archived_raw, list):
            raise _ResolutionError("invalid_core_response")
        pending = {(entry.get("call_id"), entry.get("index")) for entry in pending_raw
                   if isinstance(entry, dict) and isinstance(entry.get("call_id"), str)
                   and type(entry.get("index")) is int}
        archived = {
            (entry.get("item", {}).get("call_id"), entry.get("item", {}).get("index"))
            for entry in archived_raw if isinstance(entry, dict)
            and entry.get("thread_id") == thread_id and entry.get("generation") == generation
            and isinstance(entry.get("item"), dict)
            and isinstance(entry["item"].get("call_id"), str)
            and type(entry["item"].get("index")) is int
        }
        selected = {(item["call_id"], item["index"]) for item in items}
        already = selected & archived
        to_archive = selected & pending
        if selected != already | to_archive:
            raise _ResolutionError("target_not_pending")
        if to_archive:
            post_body = {
                "thread_id": thread_id,
                "generation": generation,
                "items": [item for item in items if (item["call_id"], item["index"]) in to_archive],
                "reason": "superseded",
                "authority": "user_reviewed",
                "evidence_digest": evidence_digest,
            }
            response = _core_json_request(endpoint, token, "/v1/input-attention/archive", "POST", post_body, timeout)
            if response.get("thread_id") != thread_id or response.get("generation") != generation:
                raise _ResolutionError("archive_confirmation_mismatch")
            confirmed_archived = {
                (entry.get("item", {}).get("call_id"), entry.get("item", {}).get("index"))
                for entry in response.get("archived", []) if isinstance(entry, dict)
                and entry.get("thread_id") == thread_id and entry.get("generation") == generation
                and isinstance(entry.get("item"), dict)
                and isinstance(entry["item"].get("call_id"), str)
                and type(entry["item"].get("index")) is int
            } if isinstance(response.get("archived"), list) else set()
            remaining = {
                (entry.get("call_id"), entry.get("index"))
                for entry in response.get("pending", []) if isinstance(entry, dict)
                and isinstance(entry.get("call_id"), str) and type(entry.get("index")) is int
            } if isinstance(response.get("pending"), list) else set()
            if (not to_archive.issubset(confirmed_archived) or to_archive & remaining
                    or not (pending - to_archive).issubset(remaining)):
                raise _ResolutionError("archive_confirmation_mismatch")
        return {
            "resolution": "already_resolved" if not to_archive else "resolved",
            "thread_id": thread_id,
            "generation": generation,
            "resolved": [item for item in items if (item["call_id"], item["index"]) in to_archive],
            "already_resolved": [item for item in items if (item["call_id"], item["index"]) in already],
        }
    except ValueError as error:
        code = str(error) if str(error) in {
            "invalid_arguments", "invalid_thread_id", "invalid_items", "invalid_item",
            "invalid_call_id", "invalid_index", "duplicate_item", "invalid_evidence_digest",
        } else "invalid_request"
    except _ResolutionError as error:
        code = error.code
    except Exception:
        code = "internal_error"
    result: dict[str, Any] = {"resolution": "failure", "code": code}
    if (isinstance(thread_id, str) and thread_id and len(thread_id.encode("utf-8")) <= 512
            and thread_id.strip() == thread_id and not any(ord(char) < 32 for char in thread_id)
            and not _contains_sensitive_marker(thread_id)):
        result["thread_id"] = thread_id
    return result


TOOL_SCHEMA: dict[str, Any] = {
    "name": TOOL_NAME,
    "description": "Report a concise, sanitized task or agent status to the local PetCrew overlay.",
    "inputSchema": {
        "type": "object",
        "additionalProperties": False,
        "required": ["status", "task_title"],
        "properties": {
            "status": {"type": "string", "enum": sorted(_REPORT_STATUSES)},
            "task_title": {"type": "string", "minLength": 1, "maxLength": 120},
            "action": {"type": "string", "maxLength": 160},
            "progress_label": {"type": "string", "maxLength": 160},
            "current": {"type": "integer", "minimum": 0},
            "total": {"type": "integer", "minimum": 1},
            "summary": {"type": "string", "maxLength": 500},
            "session_id": {"type": "string", "maxLength": 300},
            "agent_id": {"type": "string", "maxLength": 300},
            "parent_agent_id": {"type": "string", "maxLength": 300},
        },
    },
}

RESOLVE_TOOL_SCHEMA: dict[str, Any] = {
    "name": RESOLVE_INPUT_TOOL_NAME,
    "description": "Archive exact async questions already answered by the user in the named Codex chat.",
    "inputSchema": {
        "type": "object",
        "additionalProperties": False,
        "required": ["thread_id", "items", "evidence_digest"],
        "properties": {
            "thread_id": {"type": "string", "minLength": 1, "maxLength": 512},
            "items": {
                "type": "array", "minItems": 1, "maxItems": MAX_RESOLUTION_ITEMS,
                "items": {
                    "type": "object", "additionalProperties": False,
                    "required": ["call_id", "index"],
                    "properties": {
                        "call_id": {"type": "string", "minLength": 1, "maxLength": 256},
                        "index": {"type": "integer", "minimum": 0, "maximum": 31},
                    },
                },
            },
            "evidence_digest": {"type": "string", "pattern": "^[0-9a-fA-F]{64}$"},
        },
    },
}


def _rpc_result(request_id: Any, result: dict[str, Any]) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": request_id, "result": result}


def _rpc_error(request_id: Any, code: int, message: str) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}}


def handle_rpc(
    message: Any,
    reporter: Callable[[dict[str, Any]], bool] = post_event,
) -> dict[str, Any] | None:
    if not isinstance(message, dict):
        return _rpc_error(None, -32600, "Invalid Request")
    request_id = message.get("id")
    method = message.get("method")
    if not isinstance(method, str):
        return _rpc_error(request_id, -32600, "Invalid Request")
    if request_id is None and method.startswith("notifications/"):
        return None
    if method == "initialize":
        params = message.get("params")
        requested = params.get("protocolVersion") if isinstance(params, dict) else None
        protocol = requested if isinstance(requested, str) and requested else "2024-11-05"
        return _rpc_result(
            request_id,
            {
                "protocolVersion": protocol,
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": {"name": "petcrew", "version": "0.1.0"},
            },
        )
    if method == "ping":
        return _rpc_result(request_id, {})
    if method == "tools/list":
        return _rpc_result(request_id, {"tools": [TOOL_SCHEMA, RESOLVE_TOOL_SCHEMA]})
    if method == "tools/call":
        params = message.get("params")
        if not isinstance(params, dict) or params.get("name") not in {TOOL_NAME, RESOLVE_INPUT_TOOL_NAME}:
            return _rpc_error(request_id, -32602, "Unknown tool")
        if params.get("name") == RESOLVE_INPUT_TOOL_NAME:
            result = resolve_answered_inputs(params.get("arguments", {}))
            failed = result.get("resolution") == "failure"
            text = (
                f"Вопросы обработаны: {result.get('resolution')} для указанного чата."
                if not failed else f"Вопросы остались ожидающими: {result.get('code', 'internal_error')}."
            )
            return _rpc_result(
                request_id,
                {
                    "content": [{"type": "text", "text": text}],
                    "structuredContent": result,
                    "isError": failed,
                },
            )
        try:
            event = event_from_report(params.get("arguments", {}))
            delivered = bool(reporter(event))
            text = (
                "Статус передан в локальный PetCrew."
                if delivered
                else "PetCrew сейчас не запущен; основная работа продолжается."
            )
            return _rpc_result(
                request_id,
                {
                    "content": [{"type": "text", "text": text}],
                    "structuredContent": {"delivered": delivered},
                    "isError": False,
                },
            )
        except ValueError as error:
            return _rpc_result(
                request_id,
                {
                    "content": [{"type": "text", "text": f"Некорректный статус: {error}."}],
                    "structuredContent": {"delivered": False},
                    "isError": True,
                },
            )
        except Exception:
            return _rpc_result(
                request_id,
                {
                    "content": [
                        {"type": "text", "text": "PetCrew недоступен; основная работа продолжается."}
                    ],
                    "structuredContent": {"delivered": False},
                    "isError": False,
                },
            )
    if method == "shutdown":
        return _rpc_result(request_id, {})
    return _rpc_error(request_id, -32601, "Method not found")


def run_mcp(stdin: TextIO = sys.stdin, stdout: TextIO = sys.stdout) -> int:
    for line in stdin:
        if not line.strip():
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            response = _rpc_error(None, -32700, "Parse error")
        else:
            response = handle_rpc(message)
        if response is not None:
            stdout.write(json.dumps(response, ensure_ascii=False, separators=(",", ":")) + "\n")
            stdout.flush()
    return 0


def run_resolve_answered(stdin: TextIO = sys.stdin, stdout: TextIO = sys.stdout) -> int:
    try:
        raw = stdin.read(MAX_RESOLUTION_REQUEST_BYTES + 1)
        if len(raw.encode("utf-8")) > MAX_RESOLUTION_REQUEST_BYTES:
            result = {"resolution": "failure", "code": "request_too_large"}
        else:
            result = resolve_answered_inputs(json.loads(raw))
    except (json.JSONDecodeError, UnicodeError):
        result = {"resolution": "failure", "code": "invalid_json"}
    except Exception:
        result = {"resolution": "failure", "code": "internal_error"}
    stdout.write(json.dumps(result, ensure_ascii=False, separators=(",", ":")) + "\n")
    stdout.flush()
    return 0 if result.get("resolution") in {"resolved", "already_resolved"} else 1


_NATIVE_DIAGNOSTIC_STAGES = {
    "validation", "discovery", "request", "transport", "core", "response", "complete"
}
_NATIVE_DIAGNOSTIC_REASONS = {
    "invalid_child_id", "invalid_root_id", "same_child_and_root", "invalid_turn_id",
    "connection_unavailable", "http_error", "transport_error", "timeout",
    "response_invalid", "ack_mismatch", "acknowledged", "internal_error",
}
_NATIVE_CORE_ERROR_REASONS = {
    "unauthorized", "payload_too_large", "invalid_native_json", "invalid_native_identity",
    "native_nonce_mismatch", "native_attempt_closed", "native_ack_pending",
    "native_ack_missing", "native_ack_invalid", "native_consumer_busy",
    "native_consumer_missing", "native_capacity_reached", "native_storage_unavailable",
    "native_database_missing", "native_database_unavailable", "native_relation_gap",
    "native_rollout_missing", "native_turn_missing", "native_turn_inactive",
    "native_attempt_expired", "request_cancelled", "native_ack_mismatch", "store_unavailable",
}
_NATIVE_DIAGNOSTIC_REQUIRED_KEYS = {
    "schema_version", "occurred_at", "stage", "reason", "elapsed_ms", "elapsed_ms_capped"
}
_NATIVE_DIAGNOSTIC_OPTIONAL_KEYS = {
    "child_id_hash", "turn_id_hash", "start_id", "error_class", "core_reason", "http_status"
}
_NATIVE_DIAGNOSTIC_ERROR_CLASSES = {
    "HTTPError", "TimeoutError", "URLError", "OSError", "JSONDecodeError",
    "ValueError", "TypeError", "Exception",
}


def _valid_native_start_diagnostic(diagnostic: Any) -> bool:
    if type(diagnostic) is not dict:
        return False
    if any(type(key) is not str for key in diagnostic):
        return False
    keys = set(diagnostic)
    if not _NATIVE_DIAGNOSTIC_REQUIRED_KEYS.issubset(keys):
        return False
    if keys - (_NATIVE_DIAGNOSTIC_REQUIRED_KEYS | _NATIVE_DIAGNOSTIC_OPTIONAL_KEYS):
        return False
    if type(diagnostic.get("schema_version")) is not int or diagnostic["schema_version"] != 1:
        return False
    if type(diagnostic.get("stage")) is not str or diagnostic["stage"] not in _NATIVE_DIAGNOSTIC_STAGES:
        return False
    if type(diagnostic.get("reason")) is not str or diagnostic["reason"] not in _NATIVE_DIAGNOSTIC_REASONS:
        return False
    if type(diagnostic.get("elapsed_ms")) is not int or not 0 <= diagnostic["elapsed_ms"] <= MAX_NATIVE_DIAGNOSTIC_ELAPSED_MS:
        return False
    if type(diagnostic.get("elapsed_ms_capped")) is not bool:
        return False
    timestamp = diagnostic.get("occurred_at")
    if (
        type(timestamp) is not str
        or len(timestamp) != 24
        or timestamp[4] != "-"
        or timestamp[7] != "-"
        or timestamp[10] != "T"
        or timestamp[13] != ":"
        or timestamp[16] != ":"
        or timestamp[19] != "."
        or timestamp[23] != "Z"
        or any(timestamp[index] not in "0123456789" for index in (0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18, 20, 21, 22))
    ):
        return False
    try:
        datetime.strptime(timestamp, "%Y-%m-%dT%H:%M:%S.%fZ")
    except ValueError:
        return False

    for key in ("child_id_hash", "turn_id_hash", "start_id"):
        if key in diagnostic:
            value = diagnostic[key]
            if type(value) is not str or len(value) != 64 or any(c not in "0123456789abcdef" for c in value):
                return False
    if "start_id" in diagnostic and not {"child_id_hash", "turn_id_hash"}.issubset(keys):
        return False
    if "error_class" in diagnostic:
        if type(diagnostic["error_class"]) is not str or diagnostic["error_class"] not in _NATIVE_DIAGNOSTIC_ERROR_CLASSES:
            return False
    if "core_reason" in diagnostic:
        if type(diagnostic["core_reason"]) is not str or diagnostic["core_reason"] not in _NATIVE_CORE_ERROR_REASONS:
            return False
    if "http_status" in diagnostic:
        if type(diagnostic["http_status"]) is not int or not 100 <= diagnostic["http_status"] <= 599:
            return False
        if diagnostic["stage"] != "core" or diagnostic["reason"] != "http_error":
            return False
    if "core_reason" in diagnostic and (diagnostic["stage"] != "core" or diagnostic["reason"] != "http_error"):
        return False
    stage = diagnostic["stage"]
    reason = diagnostic["reason"]
    compatible_reasons = {
        "validation": {"invalid_child_id", "invalid_root_id", "same_child_and_root", "invalid_turn_id", "internal_error"},
        "discovery": {"connection_unavailable", "internal_error"},
        "request": {"internal_error"},
        "transport": {"timeout", "transport_error"},
        "core": {"http_error"},
        "response": {"response_invalid", "ack_mismatch", "internal_error"},
        "complete": {"acknowledged"},
    }
    if reason not in compatible_reasons[stage]:
        return False
    if reason == "http_error" and (diagnostic.get("error_class") != "HTTPError" or "http_status" not in diagnostic):
        return False
    if reason == "timeout" and diagnostic.get("error_class") != "TimeoutError":
        return False
    if reason == "transport_error" and diagnostic.get("error_class") not in {"URLError", "OSError"}:
        return False
    if reason == "acknowledged" and not {"child_id_hash", "turn_id_hash", "start_id"}.issubset(keys):
        return False
    return True


def _native_identity_hash(value: str) -> str:
    return hashlib.sha256(value.encode("utf-8")).hexdigest()


def _native_transport_error_class(error: BaseException) -> str:
    if isinstance(error, (TimeoutError, socket.timeout)):
        return "TimeoutError"
    if isinstance(error, URLError):
        reason = error.reason
        if isinstance(reason, (TimeoutError, socket.timeout)):
            return "TimeoutError"
        if isinstance(reason, OSError):
            return "OSError"
        return "URLError"
    if isinstance(error, OSError):
        return "OSError"
    if isinstance(error, json.JSONDecodeError):
        return "JSONDecodeError"
    if isinstance(error, ValueError):
        return "ValueError"
    if isinstance(error, TypeError):
        return "TypeError"
    return "Exception"


def _native_core_error_reason(error: HTTPError) -> str | None:
    try:
        body = error.read(4_097)
        if len(body) > 4_096:
            return None
        value = json.loads(body)
    except Exception:
        return None
    reason = value.get("error") if isinstance(value, dict) else None
    return reason if isinstance(reason, str) and reason in _NATIVE_CORE_ERROR_REASONS else None


def _emit_native_start_diagnostic(
    diagnostic: dict[str, Any],
    data_dir: Path | None,
    gap_reporter: Callable[[dict[str, Any]], Any] | None,
) -> None:
    try:
        if gap_reporter is not None:
            gap_reporter(diagnostic)
        else:
            persist_native_start_diagnostic(diagnostic, data_dir=data_dir)
    except Exception:
        # Diagnostics are observational; they never affect hook admission or timing semantics.
        pass


def enroll_native_start(
    payload: Any,
    data_dir: Path | None = None,
    gap_reporter: Callable[[dict[str, Any]], Any] | None = None,
) -> bool:
    """Await one correlated durable ack and emit bounded, privacy-safe diagnostics."""
    if not isinstance(payload, dict) or payload.get("hook_event_name") != "SubagentStart":
        return False

    started_at = time.monotonic()
    stage = "validation"
    reason = "internal_error"
    child_hash: str | None = None
    turn_hash: str | None = None
    start_id: str | None = None
    error_class: str | None = None
    core_reason: str | None = None
    http_status: int | None = None

    def finish(admitted: bool) -> bool:
        elapsed = max(0, int((time.monotonic() - started_at) * 1_000))
        elapsed_capped = elapsed > MAX_NATIVE_DIAGNOSTIC_ELAPSED_MS
        diagnostic: dict[str, Any] = {
            "schema_version": 1,
            "occurred_at": occurred_at(),
            "stage": stage if stage in _NATIVE_DIAGNOSTIC_STAGES else "response",
            "reason": reason if reason in _NATIVE_DIAGNOSTIC_REASONS else "internal_error",
            "elapsed_ms": min(elapsed, MAX_NATIVE_DIAGNOSTIC_ELAPSED_MS),
            "elapsed_ms_capped": elapsed_capped,
        }
        if child_hash is not None:
            diagnostic["child_id_hash"] = child_hash
        if turn_hash is not None:
            diagnostic["turn_id_hash"] = turn_hash
        if start_id is not None:
            diagnostic["start_id"] = start_id
        if error_class is not None:
            diagnostic["error_class"] = error_class
        if core_reason is not None:
            diagnostic["core_reason"] = core_reason
        if http_status is not None and 100 <= http_status <= 599:
            diagnostic["http_status"] = http_status
        _emit_native_start_diagnostic(diagnostic, data_dir, gap_reporter)
        return admitted

    child = payload.get("agent_id")
    root = payload.get("session_id")
    turn = payload.get("turn_id")
    try:
        try:
            child_valid = isinstance(child, str) and str(uuid.UUID(child)) == child
        except (ValueError, TypeError, AttributeError):
            child_valid = False
        if not child_valid:
            reason = "invalid_child_id"
            return finish(False)
        child_hash = _native_identity_hash(child)
        try:
            root_valid = isinstance(root, str) and str(uuid.UUID(root)) == root
        except (ValueError, TypeError, AttributeError):
            root_valid = False
        if not root_valid:
            reason = "invalid_root_id"
            return finish(False)
        if child == root:
            reason = "same_child_and_root"
            return finish(False)
        if not isinstance(turn, str) or not turn or len(turn) > 256 or any(ord(c) < 32 for c in turn):
            reason = "invalid_turn_id"
            return finish(False)
        turn_hash = _native_identity_hash(turn)
        start_id = hashlib.sha256(f"native-start\0{child}\0{turn}".encode()).hexdigest()

        stage = "discovery"
        connection = discover_connection(data_dir)
        if connection is None:
            reason = "connection_unavailable"
            return finish(False)
        endpoint, token = connection
        nonce = secrets.token_hex(16)
        request = {
            "schema_version": 1,
            "hook_event_name": "SubagentStart",
            "child_thread_id": child,
            "root_session_id": root,
            "child_turn_id": turn,
            "request_nonce": nonce,
        }
        body = json.dumps(request, separators=(",", ":")).encode("utf-8")
        req = Request(
            endpoint + "/v1/codex/native-start",
            data=body,
            method="POST",
            headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
        )
        stage = "request"
        try:
            with urlopen(req, timeout=1.75) as response:
                stage = "response"
                raw = response.read(4097)
                if response.status != 200 or len(raw) > 4096:
                    reason = "response_invalid"
                    return finish(False)
                ack = json.loads(raw)
        except HTTPError as error:
            stage = "core"
            reason = "http_error"
            error_class = "HTTPError"
            core_reason = _native_core_error_reason(error)
            http_status = error.code
            return finish(False)
        except (URLError, TimeoutError, socket.timeout, OSError) as error:
            stage = "transport"
            error_class = _native_transport_error_class(error)
            reason = "timeout" if error_class == "TimeoutError" else "transport_error"
            return finish(False)
        except json.JSONDecodeError as error:
            stage = "response"
            reason = "response_invalid"
            error_class = "JSONDecodeError"
            return finish(False)

        stage = "response"
        if not isinstance(ack, dict):
            reason = "ack_mismatch"
            return finish(False)
        admitted = (
            ack.get("schema_version") == 1
            and ack.get("status") == "acknowledged"
            and ack.get("child_thread_id") == child
            and ack.get("child_turn_id") == turn
            and ack.get("root_session_id") == root
            and ack.get("request_nonce") == nonce
            and ack.get("start_id") == start_id
            and isinstance(ack.get("binding_id"), str)
            and len(ack["binding_id"]) == 32
            and isinstance(ack.get("ack_id"), str)
            and len(ack["ack_id"]) == 64
            and all(c in "0123456789abcdef" for c in ack["binding_id"] + ack["ack_id"])
        )
        reason = "acknowledged" if admitted else "ack_mismatch"
        if admitted:
            stage = "complete"
        return finish(admitted)
    except (ValueError, TypeError, KeyError, OSError, json.JSONDecodeError) as error:
        error_class = _native_transport_error_class(error)
        reason = "internal_error"
        return finish(False)
    except Exception as error:
        error_class = _native_transport_error_class(error)
        reason = "internal_error"
        return finish(False)


def run_hook(stdin: TextIO = sys.stdin) -> int:
    try:
        raw = stdin.read(MAX_HOOK_BYTES + 1)
        if len(raw) > MAX_HOOK_BYTES:
            return 0
        payload = json.loads(raw)
        enroll_native_start(payload)
        event = event_from_hook(payload)
        if event is not None:
            persist_registry_event(event)
            post_event(event)
            if isinstance(payload, dict) and payload.get('hook_event_name') == 'PermissionRequest':
                from codex_approval_status import register_permission_watch
                register_permission_watch(payload, event)
    except Exception:
        pass
    return 0


def main(argv: list[str] | None = None) -> int:
    arguments = sys.argv[1:] if argv is None else argv
    if arguments == ["hook"]:
        return run_hook()
    if arguments == ["mcp"]:
        return run_mcp()
    if arguments == ["resolve-answered"]:
        return run_resolve_answered()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
