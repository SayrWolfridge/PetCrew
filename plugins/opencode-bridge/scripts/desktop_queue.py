from __future__ import annotations

from dataclasses import dataclass
import json
import math
import os
from pathlib import Path
import re
import subprocess
import threading
from typing import Callable
import uuid
import desktop_cli


MAX_STREAM_BYTES = 64 * 1024
MAX_CONFIG_BYTES = 64 * 1024
MAX_PROMPT_BYTES = 16 * 1024
_RECEIPT = re.compile(
    rb"Queued message ([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}) "
    rb"for thread ([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\."
)


@dataclass(frozen=True)
class QueueEvidence:
    accepted: bool = False
    queue_message_id: str | None = None
    exit_code: int | None = None
    error_class: str | None = None
    spawned: bool = False


def _canonical_uuid(value: object) -> bool:
    if not isinstance(value, str):
        return False
    try:
        return str(uuid.UUID(value)) == value
    except (ValueError, AttributeError):
        return False


def _config_path(config_path: str | os.PathLike[str] | None) -> Path | None:
    if config_path is not None:
        return Path(config_path)
    local_app_data = os.environ.get("LOCALAPPDATA")
    if not local_app_data:
        return None
    return Path(local_app_data) / "opencode-bridge" / "relay" / "desktop-queue.json"


def config_for_source(
    source_task_id: str,
    config_path: str | os.PathLike[str] | None = None,
) -> Path | None:
    """Return the explicitly approved executable for this source, if valid."""
    if not _canonical_uuid(source_task_id):
        return None
    path = _config_path(config_path)
    if path is None:
        return None
    try:
        with path.open("rb") as stream:
            raw = stream.read(MAX_CONFIG_BYTES + 1)
        if len(raw) > MAX_CONFIG_BYTES:
            return None
        payload = json.loads(raw.decode("utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError):
        return None
    required_keys = {
        "schema_version", "enabled", "codex_executable", "source_task_ids",
        "paused_source_task_ids",
    }
    optional_keys = {"all_bound_sources", "codex_executable_mode"}
    if not isinstance(payload, dict) or not required_keys <= set(payload) or set(payload) - required_keys - optional_keys:
        return None
    all_bound_sources = payload.get("all_bound_sources", False)
    if type(all_bound_sources) is not bool:
        return None
    if type(payload["schema_version"]) is not int or payload["schema_version"] != 1:
        return None
    if payload["enabled"] is not True:
        return None
    mode = payload.get("codex_executable_mode", "pinned")
    if not isinstance(mode, str) or mode not in {"pinned", "desktop_managed"}:
        return None
    executable = payload["codex_executable"]
    if not isinstance(executable, str) or not executable:
        return None
    executable_path = Path(executable)
    if not executable_path.is_absolute() or executable_path.suffix.lower() != ".exe":
        return None
    sources = payload["source_task_ids"]
    paused = payload["paused_source_task_ids"]
    if not isinstance(sources, list) or not isinstance(paused, list):
        return None
    if any(not _canonical_uuid(item) for item in sources + paused):
        return None
    if source_task_id in paused or (not all_bound_sources and source_task_id not in sources):
        return None
    if mode == "desktop_managed":
        return desktop_cli.resolve_desktop_cli(executable_path)
    try:
        if not executable_path.is_file():
            return None
    except OSError:
        return None
    return executable_path


def _drain(stream, result: list[bytes], oversized: list[bool]) -> None:
    retained = bytearray()
    try:
        while True:
            chunk = stream.read(8192)
            if not chunk:
                break
            remaining = MAX_STREAM_BYTES + 1 - len(retained)
            if remaining > 0:
                retained.extend(chunk[:remaining])
            if len(retained) > MAX_STREAM_BYTES:
                oversized[0] = True
    except Exception:
        oversized[0] = True
    result.append(bytes(retained[: MAX_STREAM_BYTES + 1]))


def _close_finished_pipes(process, readers: list[threading.Thread]) -> None:
    for stream, reader in zip((process.stdout, process.stderr), readers):
        if not reader.is_alive():
            try:
                stream.close()
            except Exception:
                pass


def _stop_child(process) -> int | None:
    try:
        process.kill()
    except Exception:
        pass
    try:
        return process.wait(timeout=2)
    except Exception:
        return None


def _parse_receipt(stdout: bytes, source_task_id: str) -> tuple[str | None, str | None]:
    # A final newline is accepted as the single receipt line terminator.
    lines = stdout.splitlines()
    if len(lines) != 1 or not lines[0]:
        return None, "invalid_receipt"
    match = _RECEIPT.fullmatch(lines[0])
    if match is None:
        return None, "invalid_receipt"
    message_id, recipient = (part.decode("ascii") for part in match.groups())
    if recipient != source_task_id:
        return None, "foreign_receipt"
    return message_id, None


def submit_queue(
    executable: str | os.PathLike[str],
    source_task_id: str,
    prompt: str,
    workspace: str | os.PathLike[str],
    *,
    timeout_seconds: float = 30,
    process_factory: Callable = subprocess.Popen,
) -> QueueEvidence:
    """Submit one queue message and retain only bounded, sanitized evidence."""
    if not _canonical_uuid(source_task_id):
        return QueueEvidence(False, error_class="invalid_source", spawned=False)
    if not isinstance(prompt, str) or not prompt:
        return QueueEvidence(False, error_class="invalid_request", spawned=False)
    try:
        prompt_size = len(prompt.encode("utf-8"))
        valid_timeout = (
            isinstance(timeout_seconds, (int, float))
            and not isinstance(timeout_seconds, bool)
            and math.isfinite(timeout_seconds)
            and timeout_seconds > 0
        )
    except (OverflowError, UnicodeError, TypeError, ValueError):
        valid_timeout = False
        prompt_size = MAX_PROMPT_BYTES + 1
    if not valid_timeout or prompt_size > MAX_PROMPT_BYTES:
        return QueueEvidence(False, error_class="invalid_request", spawned=False)
    argv = [
        os.fspath(executable), "queue", "--thread", source_task_id,
        "--message", prompt,
    ]
    creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0
    try:
        process = process_factory(
            argv,
            cwd=os.fspath(workspace),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            shell=False,
            creationflags=creationflags,
        )
    except Exception:
        return QueueEvidence(False, error_class="spawn_failed", spawned=False)

    stdout_parts: list[bytes] = []
    stderr_parts: list[bytes] = []
    oversized = [False]
    readers = [
        threading.Thread(target=_drain, args=(process.stdout, stdout_parts, oversized), daemon=True),
        threading.Thread(target=_drain, args=(process.stderr, stderr_parts, oversized), daemon=True),
    ]
    for reader in readers:
        reader.start()
    try:
        exit_code = process.wait(timeout=timeout_seconds)
    except subprocess.TimeoutExpired:
        exit_code = _stop_child(process)
        for reader in readers:
            reader.join(timeout=2)
        _close_finished_pipes(process, readers)
        return QueueEvidence(False, exit_code=exit_code, error_class="timeout", spawned=True)
    except Exception:
        _stop_child(process)
        for reader in readers:
            reader.join(timeout=2)
        _close_finished_pipes(process, readers)
        return QueueEvidence(False, error_class="wait_failed", spawned=True)

    for reader in readers:
        reader.join(timeout=2)
    _close_finished_pipes(process, readers)
    if any(reader.is_alive() for reader in readers):
        return QueueEvidence(False, exit_code=exit_code, error_class="stream_incomplete", spawned=True)
    if oversized[0]:
        return QueueEvidence(False, exit_code=exit_code, error_class="output_too_large", spawned=True)
    stdout = stdout_parts[0] if stdout_parts else b""
    if exit_code != 0:
        return QueueEvidence(False, exit_code=exit_code, error_class="nonzero_exit", spawned=True)
    message_id, error = _parse_receipt(stdout, source_task_id)
    if error is not None:
        return QueueEvidence(False, exit_code=exit_code, error_class=error, spawned=True)
    return QueueEvidence(True, queue_message_id=message_id, exit_code=0, spawned=True)


def wake_native_thread(thread_id: str, *, launcher: Callable[..., object] | None = None) -> dict[str, object]:
    """Wake one exact Codex thread through the registered Windows protocol."""
    if not _canonical_uuid(thread_id):
        return {"accepted": False, "error_class": "invalid_target"}
    if os.name != "nt":
        return {"accepted": False, "error_class": "unsupported_platform"}
    uri = f"codex://threads/wake/{thread_id}"
    try:
        if launcher is None:
            launcher = os.startfile
        # ShellExecute opens the registered protocol; SW_HIDE keeps dispatch hidden.
        launcher(uri, show_cmd=0)
    except Exception:
        return {"accepted": False, "error_class": "protocol_dispatch_failed"}
    return {"accepted": True, "error_class": None}
