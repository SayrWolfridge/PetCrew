"""Recognize a versioned Relay input in a completed turn from the local Desktop history."""

from contextlib import closing
import json
import sqlite3
import uuid
from pathlib import Path


MAX_ROLLOUT_WINDOW = 2 * 1024 * 1024
WITNESS_MARKER = "\nPetCrew Relay delivery witness v1."


def _read_tail(history):
    history.seek(0, 2)
    start = max(0, history.tell() - MAX_ROLLOUT_WINDOW)
    history.seek(start)
    data = history.read(MAX_ROLLOUT_WINDOW)
    lines = data.split(b"\n")
    # The first fragment can start within a row and the last can still be writing.
    return lines[1:-1] if start else lines[:-1]


def _has_finished_input(lines, expected_text):
    turn = None
    found = False
    for raw in lines:
        try:
            record = json.loads(raw)
        except (ValueError, UnicodeError):
            turn = None
            found = False
            continue
        if not isinstance(record, dict) or not isinstance(record.get("payload"), dict):
            continue
        payload = record["payload"]
        kind = record.get("type"), payload.get("type")
        if kind == ("event_msg", "task_started"):
            turn = payload.get("turn_id")
            found = False
        elif kind == ("response_item", "message") and turn and payload.get("role") == "user":
            content = payload.get("content")
            if isinstance(content, list) and len(content) == 1 and isinstance(content[0], dict):
                found = found or (content[0].get("type") == "input_text"
                                  and content[0].get("text") == expected_text)
        elif record.get("type") == "event_msg" and payload.get("type") in ("task_complete", "turn_aborted"):
            if found and turn == payload.get("turn_id") and payload["type"] == "task_complete":
                return True
            turn = None
            found = False
    return False


def finished_notice_visible(codex_home: Path, source: str, expected_text: str) -> bool:
    """Use only the registered source rollout; retain the slot on any evidence gap."""
    try:
        if str(uuid.UUID(source)) != source or not expected_text.endswith(WITNESS_MARKER):
            return False
        home = codex_home.resolve(strict=True)
        state = home / "state_5.sqlite"
        if not state.is_file() or state.is_symlink():
            return False
        with closing(sqlite3.connect(state.as_uri() + "?mode=ro", uri=True, timeout=0.05)) as db:
            db.execute("PRAGMA query_only=ON")
            row = db.execute("SELECT rollout_path FROM threads WHERE id=? AND archived=0", (source,)).fetchone()
        if row is None:
            return False
        rollout = Path(row[0]).resolve(strict=True)
        if not rollout.is_relative_to(home / "sessions") or not rollout.is_file():
            return False
        with rollout.open("rb") as history:
            first = history.readline(65536)
            meta = json.loads(first)
            if (not first.endswith(b"\n") or meta.get("type") != "session_meta"
                    or meta.get("payload", {}).get("id") != source):
                return False
            return _has_finished_input(_read_tail(history), expected_text)
    except (OSError, sqlite3.Error, TypeError, ValueError, AttributeError):
        return False
