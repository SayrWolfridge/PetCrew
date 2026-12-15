"""Bounded approval-status observer using the installed Codex app-tools MCP."""
from __future__ import annotations

from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import threading
import time
import uuid
from typing import Any, Callable

VERSION = 1
MAX_WATCH_BYTES = 8192
MAX_WATCHES_PER_CYCLE = 64
MAX_RECENT_ROWS = 1000
MAX_TARGETS = 8
MAX_RESPONSE_BYTES = 2 * 1024 * 1024
CALL_DEADLINE_SECONDS = 5.0
OBSERVER_INTERVAL_SECONDS = 5.0
TERMINAL_TURN_STATUSES = {"completed", "failed", "cancelled", "interrupted"}
UUID_RE = re.compile(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}$")
_io_lock = threading.Lock()
_watch_cursors: dict[str, str] = {}


def _bridge():
    import importlib.util

    path = Path(__file__).with_name("petcrew_bridge.py")
    name = "_petcrew_approval_status_bridge"
    existing = sys.modules.get(name)
    if existing is not None:
        return existing
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise RuntimeError("bridge unavailable")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def _opaque(value: str, prefix: str) -> str:
    return f"{prefix}{hashlib.sha256(value.encode('utf-8')).hexdigest()}"


def _raw_uuid(value: Any) -> bool:
    if not isinstance(value, str) or not UUID_RE.fullmatch(value):
        return False
    try:
        return str(uuid.UUID(value)) == value
    except ValueError:
        return False


def _watch_dir(data_dir: Path) -> Path:
    return data_dir / "approval-watch"


def _watch_key(session_id: str, agent_id: str) -> str:
    return hashlib.sha256(f"codex\0{session_id}\0{agent_id}".encode("utf-8")).hexdigest()


def _safe_template(event: dict[str, Any]) -> dict[str, Any] | None:
    allowed = {"protocol_version", "event_id", "sequence", "occurred_at", "provider", "session_id", "agent_id", "parent_agent_id", "event_type", "payload"}
    required = allowed - {"parent_agent_id"}
    if set(event) - allowed or not required.issubset(event):
        return None
    payload = event.get("payload")
    if (
        not isinstance(payload, dict)
        or set(payload) - {"task", "phase", "current_action", "attention", "project"}
        or payload.get("phase") != "waiting_approval"
        or event.get("event_type") != "agent.attention_requested"
        or event.get("provider") != "codex"
        or not isinstance(event.get("event_id"), str)
        or not isinstance(event.get("sequence"), int)
        or isinstance(event.get("sequence"), bool)
        or not isinstance(event.get("occurred_at"), str)
    ):
        return None
    task, attention = payload.get("task"), payload.get("attention")
    if not isinstance(task, dict) or set(task) != {"title", "detail"} or not isinstance(task.get("title"), str) or task.get("detail") is not None:
        return None
    if not isinstance(attention, dict) or set(attention) != {"kind", "summary", "requested_at"} or attention.get("kind") != "approval" or not isinstance(attention.get("summary"), str) or not isinstance(attention.get("requested_at"), str):
        return None
    project = payload.get("project")
    if project is not None and (not isinstance(project, dict) or set(project) != {"id", "name", "path"} or not isinstance(project.get("id"), str) or not isinstance(project.get("name"), str) or project.get("path") is not None):
        return None
    try:
        raw = json.dumps(event, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")
        if len(raw) > MAX_WATCH_BYTES // 2:
            return None
        clean = json.loads(raw)
    except (TypeError, ValueError):
        return None
    return clean


def _runtime_data_dir(override: Path | None = None) -> Path | None:
    return _bridge()._runtime_data_dir(override)


def _client_admission(environ: dict[str, str] | None = None, cache_root: Path | None = None) -> tuple[Path, Path] | None:
    env = os.environ if environ is None else environ
    node = env.get("CODEX_MCP_NODE_PATH", "")
    pipe = env.get("CODEX_APP_TOOLS_PIPE_PATH", "")
    if not node or not pipe.startswith("\\\\.\\pipe\\"):
        return None
    node_path = Path(node)
    if not node_path.is_file() or node_path.is_symlink():
        return None
    roots = [cache_root] if cache_root is not None else []
    codex_home = env.get("CODEX_HOME")
    user_profile = env.get("USERPROFILE")
    if codex_home:
        roots.append(Path(codex_home))
    if user_profile:
        roots.append(Path(user_profile) / ".codex")
    if not roots:
        roots.append(Path.home() / ".codex")
    for root in roots:
        if root is None:
            continue
        base = root / "plugins" / "cache" / "openai-bundled" / "codex-app-tools"
        try:
            versions = sorted((item for item in base.iterdir() if item.is_dir()), reverse=True)[:16]
        except OSError:
            continue
        for version_dir in versions:
            manifest = version_dir / ".mcp.json"
            server = version_dir / "server.mjs"
            try:
                if version_dir.is_symlink() or manifest.is_symlink() or server.is_symlink() or not manifest.is_file() or not server.is_file() or manifest.stat().st_size > 32768:
                    continue
                data = json.loads(manifest.read_text(encoding="utf-8"))
                config = data.get("mcpServers", {}).get("codex_app")
                if not isinstance(config, dict) or config.get("cwd") != version_dir.as_posix():
                    continue
                return node_path, server
            except (OSError, ValueError, json.JSONDecodeError):
                continue
    return None


def _spawn_observer(data_dir: Path) -> bool:
    admission = _client_admission()
    if admission is None:
        return False
    kwargs: dict[str, Any] = {
        "stdin": subprocess.DEVNULL,
        "stdout": subprocess.DEVNULL,
        "stderr": subprocess.DEVNULL,
        "close_fds": True,
    }
    if os.name == "nt":
        kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0) | getattr(subprocess, "DETACHED_PROCESS", 0)
    else:
        kwargs["start_new_session"] = True
    try:
        subprocess.Popen([sys.executable, str(Path(__file__).resolve()), "--observe", str(data_dir)], **kwargs)
        return True
    except OSError:
        return False


def register_permission_watch(payload: Any, event: Any, *, data_dir: Path | None = None) -> bool:
    """Persist an opaque generation watch, then best-effort start its singleton observer."""
    if not isinstance(payload, dict) or not isinstance(event, dict):
        return False
    raw_session, raw_turn = payload.get("session_id"), payload.get("turn_id")
    if not _raw_uuid(raw_session) or not _raw_uuid(raw_turn):
        return False
    session_id, agent_id = _opaque(raw_session, "session:"), _opaque(raw_turn, "turn:")
    template = _safe_template(event)
    if template is None or event.get("provider") != "codex" or event.get("session_id") != session_id or event.get("agent_id") != agent_id:
        return False
    event_id, sequence = event.get("event_id"), event.get("sequence")
    if not isinstance(event_id, str) or not event_id or not isinstance(sequence, int) or isinstance(sequence, bool) or sequence < 0:
        return False
    root = _runtime_data_dir(data_dir)
    if root is None or _client_admission() is None:
        return False
    watch = {
        "version": VERSION,
        "session_id": session_id,
        "agent_id": agent_id,
        "request_event_id": event_id,
        "sequence": sequence,
        "template": template,
    }
    try:
        encoded = json.dumps(watch, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")
        if len(encoded) >= MAX_WATCH_BYTES:
            return False
        directory = _watch_dir(root)
        directory.mkdir(parents=True, exist_ok=True)
        target = directory / f"{_watch_key(session_id, agent_id)}.json"
        temporary = target.with_name(f".{target.name}.{os.getpid()}.{uuid.uuid4().hex}.tmp")
        try:
            with _watch_guard(target) as locked:
                if not locked:
                    return False
                temporary.write_bytes(encoded)
                os.replace(temporary, target)
        finally:
            temporary.unlink(missing_ok=True)
        return _spawn_observer(root)
    except (OSError, TypeError, ValueError):
        return False


class SingletonLock:
    def __init__(self, path: Path):
        self.path = path
        self.file = None
        self.acquired = False

    def acquire(self) -> bool:
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            self.file = self.path.open("a+b")
            if self.file.seek(0, os.SEEK_END) == 0:
                self.file.write(b"\0")
                self.file.flush()
            self.file.seek(0)
            if os.name == "nt":
                import msvcrt
                msvcrt.locking(self.file.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl
                fcntl.flock(self.file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.acquired = True
        except OSError:
            if self.file is not None:
                self.file.close()
                self.file = None
        return self.acquired

    def release(self) -> None:
        if self.file is None:
            return
        if self.acquired:
            self.file.seek(0)
            if os.name == "nt":
                import msvcrt
                msvcrt.locking(self.file.fileno(), msvcrt.LK_UNLCK, 1)
            else:
                import fcntl
                fcntl.flock(self.file.fileno(), fcntl.LOCK_UN)
        self.file.close()
        self.file = None
        self.acquired = False


class WatchLock(SingletonLock):
    def acquire(self, timeout: float = 0.1) -> bool:
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            self.file = self.path.open("a+b")
            if self.file.seek(0, os.SEEK_END) == 0:
                self.file.write(b"\0")
                self.file.flush()
        except OSError:
            if self.file is not None:
                self.file.close()
                self.file = None
            return False
        deadline = time.monotonic() + timeout
        while True:
            self.file.seek(0)
            try:
                if os.name == "nt":
                    import msvcrt
                    msvcrt.locking(self.file.fileno(), msvcrt.LK_NBLCK, 1)
                else:
                    import fcntl
                    fcntl.flock(self.file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                self.acquired = True
                return True
            except OSError:
                if time.monotonic() >= deadline:
                    self.file.close()
                    self.file = None
                    return False
                time.sleep(0.005)


@contextmanager
def _watch_guard(watch_path: Path, timeout: float = 0.1):
    lock = WatchLock(watch_path.with_suffix(".lock"))
    acquired = lock.acquire(timeout)
    try:
        yield acquired
    finally:
        if acquired:
            lock.release()


def _read_watches(data_dir: Path) -> list[dict[str, Any]]:
    directory = _watch_dir(data_dir)
    cursor_key = str(directory)
    after = _watch_cursors.get(cursor_key, "")
    try:
        import heapq
        paths = heapq.nsmallest(MAX_WATCHES_PER_CYCLE, (Path(entry.path) for entry in os.scandir(directory) if entry.is_file(follow_symlinks=False) and entry.name.endswith(".json") and entry.name > after), key=lambda item: item.name)
        if after and len(paths) < MAX_WATCHES_PER_CYCLE:
            remaining = MAX_WATCHES_PER_CYCLE - len(paths)
            wrapped = heapq.nsmallest(remaining, (Path(entry.path) for entry in os.scandir(directory) if entry.is_file(follow_symlinks=False) and entry.name.endswith(".json") and entry.name <= after), key=lambda item: item.name)
            paths.extend(wrapped)
    except OSError:
        return []
    if paths:
        _watch_cursors[cursor_key] = paths[-1].name
    watches = []
    for path in paths:
        try:
            if path.stat().st_size >= MAX_WATCH_BYTES:
                continue
            value = json.loads(path.read_text(encoding="utf-8"))
            if isinstance(value, dict) and value.get("version") == VERSION and isinstance(value.get("session_id"), str) and value["session_id"].startswith("session:") and isinstance(value.get("agent_id"), str) and value["agent_id"].startswith("turn:"):
                value["_path"] = path
                watches.append(value)
        except (OSError, ValueError, json.JSONDecodeError):
            continue
    return watches


def _same_generation(path: Path, watch: dict[str, Any]) -> bool:
    try:
        if path.stat().st_size >= MAX_WATCH_BYTES:
            return False
        current = json.loads(path.read_text(encoding="utf-8"))
        return current.get("request_event_id") == watch.get("request_event_id") and current.get("sequence") == watch.get("sequence")
    except (OSError, ValueError, AttributeError, json.JSONDecodeError):
        return False


def _retire(path: Path, watch: dict[str, Any]) -> bool:
    with _watch_guard(path) as locked:
        return _retire_locked(path, watch) if locked else False


def _retire_locked(path: Path, watch: dict[str, Any]) -> bool:
    if not _same_generation(path, watch):
        return False
    try:
        path.unlink()
        return True
    except OSError:
        return False


def _codex_home() -> Path | None:
    value = os.environ.get("CODEX_HOME")
    if value:
        return Path(value)
    profile = os.environ.get("USERPROFILE")
    if profile:
        return Path(profile) / ".codex"
    return None


def _resolve_session(home: Path, opaque_session: str) -> str | None:
    path = home / "state_5.sqlite"
    try:
        uri = path.resolve().as_uri() + "?mode=ro"
        db = sqlite3.connect(uri, uri=True, timeout=0.1)
        try:
            rows = db.execute("SELECT id FROM threads ORDER BY updated_at DESC LIMIT ?", (MAX_RECENT_ROWS,)).fetchall()
        finally:
            db.close()
        matches = {row[0] for row in rows if isinstance(row[0], str) and _opaque(row[0], "session:") == opaque_session}
        return next(iter(matches)) if len(matches) == 1 else None
    except (OSError, sqlite3.Error, ValueError):
        return None


def _resolve_turn_owner(home: Path, opaque_turn: str) -> tuple[str, str, str] | None:
    path = home / "thread_history_1.sqlite"
    try:
        uri = path.resolve().as_uri() + "?mode=ro"
        db = sqlite3.connect(uri, uri=True, timeout=0.1)
        try:
            rows = db.execute("SELECT thread_id,turn_id,status FROM thread_turns ORDER BY started_at DESC LIMIT ?", (MAX_RECENT_ROWS,)).fetchall()
        finally:
            db.close()
        matches = {(owner, turn, state) for owner, turn, state in rows if isinstance(owner, str) and isinstance(turn, str) and isinstance(state, str) and _opaque(turn, "turn:") == opaque_turn}
        return next(iter(matches)) if len(matches) == 1 else None
    except (OSError, sqlite3.Error, ValueError):
        return None


def _resolve_current_turn(home: Path, raw_session: str) -> tuple[str, str] | None:
    path = home / "thread_history_1.sqlite"
    try:
        uri = path.resolve().as_uri() + "?mode=ro"
        db = sqlite3.connect(uri, uri=True, timeout=0.1)
        try:
            rows = db.execute("SELECT turn_id,status,started_at FROM thread_turns WHERE thread_id=? ORDER BY started_at DESC LIMIT 2", (raw_session,)).fetchall()
        finally:
            db.close()
        if not rows or not isinstance(rows[0][0], str) or not isinstance(rows[0][1], str):
            return None
        if len(rows) > 1 and rows[1][2] == rows[0][2] and rows[1][0] != rows[0][0]:
            return None
        return rows[0][0], rows[0][1]
    except (OSError, sqlite3.Error, ValueError):
        return None


def _has_ancestry(home: Path, child: str, ancestor: str) -> bool:
    if child == ancestor:
        return True
    path = home / "state_5.sqlite"
    seen = {child}
    current = child
    deadline = time.monotonic() + 0.5
    try:
        uri = path.resolve().as_uri() + "?mode=ro"
        db = sqlite3.connect(uri, uri=True, timeout=0.1)
        try:
            for _ in range(64):
                if time.monotonic() >= deadline:
                    return False
                parents = db.execute("SELECT DISTINCT parent_thread_id FROM thread_spawn_edges WHERE child_thread_id=? LIMIT 2", (current,)).fetchall()
                values = {row[0] for row in parents if isinstance(row[0], str)}
                if len(values) != 1:
                    return False
                parent = next(iter(values))
                if parent == ancestor:
                    return True
                if parent in seen:
                    return False
                seen.add(parent)
                current = parent
        finally:
            db.close()
        return False
    except (OSError, sqlite3.Error, ValueError):
        return False


def _resolve_identity(watch: dict[str, Any], home: Path | None = None) -> tuple[str, str, str, str, str, str] | None:
    codex_home = home or _codex_home()
    if codex_home is None:
        return None
    session = _resolve_session(codex_home, watch["session_id"])
    owner = _resolve_turn_owner(codex_home, watch["agent_id"])
    caller = _resolve_current_turn(codex_home, session) if session is not None else None
    if session is None or owner is None or caller is None or not _has_ancestry(codex_home, owner[0], session):
        return None
    if owner[0] == session and owner[1] != caller[0]:
        return None
    return session, owner[0], owner[1], caller[0], caller[1], owner[2]


def _registry_path(data_dir: Path, event: dict[str, Any]) -> Path:
    key = "\0".join((event["provider"], event["session_id"], event["agent_id"]))
    return data_dir / _bridge().REGISTRY_FOLDER / f"{hashlib.sha256(key.encode('utf-8')).hexdigest()}.json"


def _current_event(data_dir: Path, watch: dict[str, Any]) -> dict[str, Any] | None:
    template = watch.get("template")
    if not isinstance(template, dict):
        return None
    path = _registry_path(data_dir, template)
    try:
        if path.stat().st_size > _bridge().MAX_REGISTRY_EVENT_BYTES:
            return None
        event = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(event, dict) or any(event.get(key) != template.get(key) for key in ("provider", "session_id", "agent_id")):
            return None
        return event
    except (OSError, ValueError, json.JSONDecodeError):
        return None


def _content_value(result: Any) -> dict[str, Any] | None:
    if not isinstance(result, dict) or result.get("isError") is True:
        return None
    content = result.get("content")
    if not isinstance(content, list) or len(content) != 1 or not isinstance(content[0], dict) or not isinstance(content[0].get("text"), str):
        return None
    try:
        value = json.loads(content[0]["text"])
    except (ValueError, TypeError):
        return None
    return value if isinstance(value, dict) else None


def _snapshot_content(result: Any) -> dict[str, Any] | None:
    value = _content_value(result)
    if value is None:
        return None
    if "schemaVersion" in value:
        if value.get("schemaVersion") != 1 or not isinstance(value.get("polls"), list):
            return None
        polls = value["polls"]
    else:
        # Official wait_threads wire format: unlike read_thread, it has no
        # schemaVersion and returns exactly these three envelope fields.
        if set(value) != {"polls", "timedOut", "wake"} or not isinstance(value.get("timedOut"), bool) or not isinstance(value.get("polls"), list):
            return None
        polls = value["polls"]
    normalized = []
    for poll in polls:
        if not isinstance(poll, dict) or not isinstance(poll.get("thread"), dict) or not isinstance(poll.get("latestTurn"), dict):
            return None
        thread, latest = poll["thread"], poll["latestTurn"]
        if not isinstance(thread.get("id"), str) or not isinstance(thread.get("status"), dict) or not isinstance(latest.get("id"), str):
            return None
        normalized.append({
            "thread": {"id": thread["id"], "status": {key: thread["status"][key] for key in ("type", "activeFlags") if key in thread["status"]}},
            "latestTurn": {"id": latest["id"], "status": latest.get("status")},
        })
    return {"schemaVersion": 1, "polls": normalized}


def _read_thread_content(result: Any, raw_session: str, raw_turn: str) -> dict[str, Any] | None:
    value = _content_value(result)
    if value is None:
        return None
    if value.get("schemaVersion") != 1 or not isinstance(value.get("thread"), dict) or not isinstance(value.get("turns"), list):
        return None
    thread = value["thread"]
    matches = [turn for turn in value["turns"] if isinstance(turn, dict) and turn.get("id") == raw_turn]
    if thread.get("id") != raw_session or len(matches) != 1:
        return None
    # Discard page and every non-lifecycle field before any projection.
    return {"schemaVersion": 1, "polls": [{"thread": {"id": raw_session, "status": thread.get("status")}, "latestTurn": {"id": raw_turn, "status": matches[0].get("status")}}]}


def _poll_for(snapshot: dict[str, Any], raw_session: str, raw_turn: str) -> tuple[str, list[str] | None] | None:
    matches = []
    for poll in snapshot.get("polls", []):
        if not isinstance(poll, dict) or not isinstance(poll.get("thread"), dict):
            continue
        thread = poll["thread"]
        latest = poll.get("latestTurn")
        if thread.get("id") != raw_session or not isinstance(latest, dict) or latest.get("id") != raw_turn:
            continue
        matches.append((thread.get("status"), latest.get("status")))
    if len(matches) != 1:
        return None
    status, turn_status = matches[0]
    if not isinstance(status, dict):
        return None
    if status.get("type") in {"idle", "archived", "closed"} or turn_status in {"completed", "failed", "cancelled", "interrupted"}:
        return ("terminal", None)
    if status.get("type") != "active" or turn_status != "inProgress":
        return None
    flags = status.get("activeFlags")
    if not isinstance(flags, list) or any(not isinstance(flag, str) for flag in flags):
        return None
    return ("active", flags)


def _projection(flags: list[str]) -> tuple[str, str, str, str] | None:
    approval = "waitingOnApproval" in flags
    user_input = "waitingOnUserInput" in flags
    if any(flag not in {"waitingOnApproval", "waitingOnUserInput"} for flag in flags):
        return None
    if approval:
        return "waiting_approval", "approval", "Ждёт подтверждения", "agent.attention_requested"
    if user_input:
        return "waiting_input", "input", "Ждёт выбора", "agent.attention_requested"
    if not flags:
        return "working", "", "Продолжает работу", "agent.activity"
    return None


def apply_snapshot(data_dir: Path, watch: dict[str, Any], raw_session: str, raw_turn: str, snapshot: dict[str, Any], *, baseline_event: dict[str, Any] | None = None, bridge_module=None) -> str:
    """Project one exact active-turn snapshot; return updated/unchanged/retired/preserved."""
    status = _poll_for(snapshot, raw_session, raw_turn)
    path = watch["_path"]
    if status is None:
        return "preserved"
    if status[0] == "terminal":
        return "retired" if _retire(path, watch) else "preserved"
    projection = _projection(status[1] or [])
    if projection is None:
        return "preserved"
    module = bridge_module or _bridge()
    with _watch_guard(path) as locked:
        if not locked or not _same_generation(path, watch):
            return "preserved"
        current = _current_event(data_dir, watch)
        if current is None or (baseline_event is not None and current.get("event_id") != baseline_event.get("event_id")):
            return "preserved"
        payload = current.get("payload")
        if not isinstance(payload, dict):
            return "preserved"
        current_phase = payload.get("phase")
        if current_phase in {"completed", "failed", "cancelled", "error"}:
            return "retired" if _retire_locked(path, watch) else "preserved"
        if current_phase not in {"waiting_approval", "waiting_input", "working"}:
            return "preserved"
        phase, attention_kind, summary, event_type = projection
        if payload.get("phase") == phase:
            existing = payload.get("attention") if isinstance(payload.get("attention"), dict) else None
            if phase == "working" and existing is None and payload.get("current_action") == summary:
                return "unchanged"
            if phase != "working" and existing and existing.get("kind") == attention_kind and existing.get("summary") == summary and payload.get("current_action") == summary:
                return "unchanged"
        updated_payload = dict(payload)
        updated_payload["phase"] = phase
        updated_payload["current_action"] = summary
        if attention_kind:
            updated_payload["attention"] = module._attention(attention_kind, summary)
        else:
            updated_payload.pop("attention", None)
        event = module.make_event(current["session_id"], current["agent_id"], event_type, updated_payload, current.get("parent_agent_id"))
        if not module.persist_registry_event(event, data_dir, expected_event_id=current.get("event_id")):
            return "preserved"
        module.post_event(event, data_dir)
        return "updated"


class MCPStdio:
    """Minimal bounded JSON-RPC stdio client. Raw messages remain memory-only."""
    def __init__(self, process: Any, *, clock: Callable[[], float] = time.monotonic):
        self.process = process
        self.clock = clock
        self.next_id = 1
        self.queue_bytes = 0
        self.queue_lock = threading.Lock()
        self.queue: Any = __import__("queue").Queue(maxsize=128)
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self):
        try:
            while True:
                line = self.process.stdout.readline(MAX_RESPONSE_BYTES + 1)
                if not line:
                    self.queue.put(None)
                    return
                if len(line) > MAX_RESPONSE_BYTES or not line.endswith(b"\n"):
                    self.queue.put(ValueError("response bound"))
                    return
                with self.queue_lock:
                    if self.queue_bytes + len(line) > MAX_RESPONSE_BYTES:
                        self.queue.put(ValueError("response bound"))
                        return
                    self.queue_bytes += len(line)
                self.queue.put(line)
        except Exception:
            self.queue.put(None)

    def request(self, method: str, params: dict[str, Any] | None = None, *, metadata: dict[str, Any] | None = None, timeout: float = CALL_DEADLINE_SECONDS) -> dict[str, Any] | None:
        deadline = self.clock() + min(CALL_DEADLINE_SECONDS, max(0.0, timeout))
        request_id = self.next_id
        self.next_id += 1
        message: dict[str, Any] = {"jsonrpc": "2.0", "id": request_id, "method": method}
        if params is not None:
            message["params"] = params
        if metadata is not None:
            message.setdefault("params", {})["_meta"] = metadata
        encoded = json.dumps(message, separators=(",", ":")).encode("utf-8") + b"\n"
        if len(encoded) > MAX_RESPONSE_BYTES:
            return None
        try:
            with _io_lock:
                self.process.stdin.write(encoded)
                self.process.stdin.flush()
            response_bytes = 0
            while True:
                remaining = deadline - self.clock()
                if remaining <= 0:
                    return None
                try:
                    line = self.queue.get(timeout=remaining)
                except __import__("queue").Empty:
                    return None
                if line is None or isinstance(line, Exception):
                    return None
                with self.queue_lock:
                    self.queue_bytes = max(0, self.queue_bytes - len(line))
                response_bytes += len(line)
                if response_bytes > MAX_RESPONSE_BYTES:
                    return None
                response = json.loads(line)
                if not isinstance(response, dict) or response.get("jsonrpc") != "2.0":
                    return None
                if response.get("id") == request_id:
                    return response if "error" not in response and isinstance(response.get("result"), dict) else None
        except (OSError, ValueError, TypeError):
            return None


def _launch_mcp(admission: tuple[Path, Path], *, popen: Callable[..., Any] = subprocess.Popen) -> tuple[Any, MCPStdio] | None:
    node, server = admission
    kwargs: dict[str, Any] = {"cwd": str(server.parent), "stdin": subprocess.PIPE, "stdout": subprocess.PIPE, "stderr": subprocess.DEVNULL, "close_fds": True, "bufsize": 0}
    if os.name == "nt":
        kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0) | getattr(subprocess, "DETACHED_PROCESS", 0)
    try:
        child = popen([str(node), str(server)], **kwargs)
        return child, MCPStdio(child)
    except OSError:
        return None


def _initialize(client: MCPStdio) -> bool:
    response = client.request("initialize", {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "petcrew-approval-status", "version": "1"}})
    if response is None or response.get("result", {}).get("protocolVersion") != "2024-11-05":
        return False
    try:
        with _io_lock:
            client.process.stdin.write(b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
            client.process.stdin.flush()
    except OSError:
        return False
    tools = client.request("tools/list", {"threadStartKind": "all"})
    result = tools.get("result") if tools else None
    return bool(isinstance(result, dict) and isinstance(result.get("tools"), list) and any(isinstance(tool, dict) and tool.get("name") == "wait_threads" for tool in result["tools"]))


def _call_wait_threads(client: MCPStdio, targets: list[dict[str, str]], raw_session: str, caller_turn: str) -> dict[str, Any] | None:
    if not targets or len(targets) > MAX_TARGETS:
        return None
    response = client.request(
        "tools/call",
        {"name": "wait_threads", "arguments": {"targets": targets, "timeoutMs": 0}, "_meta": {"codex_thread_id": raw_session, "codex_turn_id": caller_turn}},
    )
    return _snapshot_content(response.get("result")) if response is not None else None


def _call_read_thread(client: MCPStdio, target_session: str, target_turn: str, caller_session: str, caller_turn: str) -> dict[str, Any] | None:
    response = client.request(
        "tools/call",
        {"name": "read_thread", "arguments": {"threadId": target_session, "turnLimit": 1, "includeOutputs": False, "maxOutputCharsPerItem": 0}, "_meta": {"codex_thread_id": caller_session, "codex_turn_id": caller_turn}},
    )
    if response is None:
        return None
    result = response.get("result")
    if not isinstance(result, dict) or result.get("isError") is True:
        return None
    content = result.get("content")
    if not isinstance(content, list) or len(content) != 1 or not isinstance(content[0], dict) or not isinstance(content[0].get("text"), str):
        return None
    return _read_thread_content(result, target_session, target_turn)


def _observe_cycle(data_dir: Path, client: MCPStdio, *, home: Path | None = None, bridge_module=None) -> int | None:
    watches = _read_watches(data_dir)
    updates = 0
    groups: dict[tuple[str, str], list[tuple[dict[str, Any], str, str, dict[str, Any]]]] = {}
    for watch in watches:
        if not _same_generation(watch["_path"], watch):
            continue
        current = _current_event(data_dir, watch)
        if current is None:
            continue
        payload = current.get("payload")
        phase = payload.get("phase") if isinstance(payload, dict) else None
        if phase in {"completed", "failed", "cancelled", "error"}:
            _retire(watch["_path"], watch)
            continue
        if not isinstance(payload, dict) or phase not in {"waiting_approval", "waiting_input", "working"}:
            continue
        identity = _resolve_identity(watch, home)
        if identity is None:
            continue
        raw_session, target_session, raw_turn, caller_turn, caller_state, target_state = identity
        if caller_state in TERMINAL_TURN_STATUSES or target_state in TERMINAL_TURN_STATUSES:
            _retire(watch["_path"], watch)
            continue
        if caller_state != "inProgress" or target_state != "inProgress":
            continue
        groups.setdefault((raw_session, caller_turn), []).append((watch, target_session, raw_turn, current))
    if not groups:
        return updates if not _read_watches(data_dir) else None
    provider_queries = 0
    provider_failures = 0
    for (raw_session, caller_turn), entries in groups.items():
        self_entries = [(watch, target_turn, baseline) for watch, target_session, target_turn, baseline in entries if target_session == raw_session]
        child_entries = [(watch, target_session, target_turn, baseline) for watch, target_session, target_turn, baseline in entries if target_session != raw_session]
        for watch, target_turn, baseline in self_entries:
            if not _same_generation(watch["_path"], watch):
                continue
            provider_queries += 1
            snapshot = _call_read_thread(client, raw_session, target_turn, raw_session, caller_turn)
            if snapshot is None:
                provider_failures += 1
                continue
            result = apply_snapshot(data_dir, watch, raw_session, target_turn, snapshot, baseline_event=baseline, bridge_module=bridge_module)
            updates += result == "updated"
        for offset in range(0, len(child_entries), MAX_TARGETS):
            batch = child_entries[offset:offset + MAX_TARGETS]
            targets = [{"threadId": target_session} for _, target_session, _, _ in batch]
            provider_queries += 1
            snapshot = _call_wait_threads(client, targets, raw_session, caller_turn)
            if snapshot is None:
                provider_failures += 1
                continue
            for watch, target_session, raw_turn, baseline in batch:
                if not _same_generation(watch["_path"], watch):
                    continue
                result = apply_snapshot(data_dir, watch, target_session, raw_turn, snapshot, baseline_event=baseline, bridge_module=bridge_module)
                updates += result == "updated"
    if provider_queries and provider_failures == provider_queries:
        return None
    return updates


def observe(data_dir: Path | None = None, *, admission: tuple[Path, Path] | None = None, home: Path | None = None, popen: Callable[..., Any] = subprocess.Popen, sleep: Callable[[float], None] = time.sleep, max_cycles: int | None = None, bridge_module=None) -> int:
    root = _runtime_data_dir(data_dir)
    if root is None:
        return 0
    lock = SingletonLock(_watch_dir(root) / ".observer.lock")
    if not lock.acquire():
        return 0
    child = None
    try:
        actual_admission = admission or _client_admission()
        if actual_admission is None:
            return 0
        launched = _launch_mcp(actual_admission, popen=popen)
        if launched is None:
            return 0
        child, client = launched
        if not _initialize(client):
            return 0
        cycles = 0
        while max_cycles is None or cycles < max_cycles:
            watches = _read_watches(root)
            if not watches or child.poll() is not None:
                break
            if _observe_cycle(root, client, home=home, bridge_module=bridge_module) is None:
                break
            cycles += 1
            if max_cycles is not None and cycles >= max_cycles:
                break
            sleep(OBSERVER_INTERVAL_SECONDS)
        return 0
    finally:
        if child is not None:
            try:
                child.stdin.close()
            except Exception:
                pass
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=1)
                except Exception:
                    child.kill()
        lock.release()


if __name__ == "__main__" and sys.argv[1:2] == ["--observe"]:
    target = Path(sys.argv[2]) if len(sys.argv) > 2 else None
    raise SystemExit(observe(target))
