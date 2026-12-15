"""Exact paginated SDK baseline through existing read-only local store files.

Version-pinned source authority: openai/codex 740e5af33c71225640e0c1c1555c514c2c93ab74.
The caller owns Core relation/admission and supplies its trusted Codex home. This
reader creates zero processes, threads, timers, services, payload files or DB rows.
"""
from __future__ import annotations

import json
import math
import sqlite3
import time
import uuid
from datetime import datetime, timezone
from pathlib import Path

from codex_app_reader import _item_hash

SUPPORTED_VERSION = "0.162.0-alpha.17.2"
MAX_ITEMS = 4096
MAX_ITEM_BYTES = 2 * 1024 * 1024
MAX_TOTAL_BYTES = 8 * 1024 * 1024
ACK_RESERVE_SECONDS = 0.25


class NativeAnchorGap(RuntimeError):
    pass


def _uuid(value: str) -> str:
    if not isinstance(value, str) or str(uuid.UUID(value)) != value:
        raise NativeAnchorGap("native_anchor_identity")
    return value


def capture_native_anchor(codex_home: Path, target_thread_id: str, *,
                          expected_turn_id: str, deadline_utc: datetime) -> dict:
    """Hash one fully projected exact active turn; elapsed work is deadline-gated."""
    target = _uuid(target_thread_id)
    if (not isinstance(expected_turn_id, str) or not expected_turn_id
            or len(expected_turn_id) > 256 or any(ord(c) < 32 for c in expected_turn_id)
            or not isinstance(deadline_utc, datetime) or deadline_utc.tzinfo is None):
        raise NativeAnchorGap("native_anchor_identity")
    remaining = (deadline_utc - datetime.now(timezone.utc)).total_seconds() - ACK_RESERVE_SECONDS
    if remaining <= 0 or not math.isfinite(remaining):
        raise NativeAnchorGap("native_anchor_deadline")
    finish = time.monotonic() + min(remaining, 1.0)

    def check():
        if time.monotonic() >= finish:
            raise NativeAnchorGap("native_anchor_deadline")

    home = Path(codex_home).resolve(strict=True)
    state_path, history_path = home / "state_5.sqlite", home / "thread_history_1.sqlite"
    for path in (state_path, history_path):
        if not path.is_file() or path.is_symlink():
            raise NativeAnchorGap("native_anchor_store")
    db = None
    try:
        check()
        db = sqlite3.connect(state_path.as_uri() + "?mode=ro", uri=True, timeout=0.05)
        db.execute("PRAGMA query_only=ON")
        db.execute("ATTACH DATABASE ? AS history", (history_path.as_uri() + "?mode=ro",))
        db.set_progress_handler(lambda: int(time.monotonic() >= finish), 100)
        db.execute("BEGIN")
        row = db.execute("SELECT rollout_path,history_mode,cli_version,archived FROM threads WHERE id=?", (target,)).fetchone()
        if row is None or row[1:] != ("paginated", SUPPORTED_VERSION, 0):
            raise NativeAnchorGap("native_anchor_producer")
        rollout = Path(row[0]).resolve(strict=True)
        if not rollout.is_relative_to(home / "sessions") or not rollout.is_file() or rollout.is_symlink():
            raise NativeAnchorGap("native_anchor_rollout")
        before = rollout.stat()
        with rollout.open("rb") as source:
            line = source.readline(65536)
        if not line.endswith(b"\n"):
            raise NativeAnchorGap("native_anchor_metadata")
        meta = json.loads(line)
        if not isinstance(meta, dict):
            raise NativeAnchorGap("native_anchor_metadata")
        payload = meta.get("payload", {})
        if not isinstance(payload, dict):
            raise NativeAnchorGap("native_anchor_metadata")
        if (meta.get("type") != "session_meta" or payload.get("id") != target
                or payload.get("cli_version") != SUPPORTED_VERSION):
            raise NativeAnchorGap("native_anchor_metadata")
        rollout_id = _uuid(payload.get("rollout_id") or target)
        projection = db.execute("SELECT next_rollout_byte_offset,next_rollout_ordinal FROM history.thread_history_projection_state WHERE thread_id=?", (rollout_id,)).fetchone()
        if projection is None or projection[0] != before.st_size or projection[1] <= 0:
            raise NativeAnchorGap("native_anchor_projection")
        turns = db.execute("SELECT turn_id,status,rollout_ordinal FROM history.thread_turns WHERE thread_id=? ORDER BY rollout_ordinal DESC LIMIT 2", (rollout_id,)).fetchall()
        if (not turns or turns[0][0:2] != (expected_turn_id, "inProgress")
                or turns[0][2] >= projection[1]):
            raise NativeAnchorGap("native_anchor_turn")
        hashes = {}
        total = 0
        cursor = db.execute("SELECT item_id,substr(CAST(item_json AS BLOB),1,?),updated_at_ordinal FROM history.thread_items WHERE thread_id=? AND turn_id=? ORDER BY rollout_ordinal,item_id LIMIT ?", (MAX_ITEM_BYTES + 1, rollout_id, expected_turn_id, MAX_ITEMS + 1))
        for item_id, raw_bytes, ordinal in cursor:
            check()
            if (len(hashes) >= MAX_ITEMS or not isinstance(raw_bytes, bytes)
                    or len(raw_bytes) > MAX_ITEM_BYTES or ordinal >= projection[1]):
                raise NativeAnchorGap("native_anchor_item_limit")
            total += len(raw_bytes)
            if total > MAX_TOTAL_BYTES:
                raise NativeAnchorGap("native_anchor_item_limit")
            raw = raw_bytes.decode("utf-8")
            item = json.loads(raw)
            if (not isinstance(item, dict) or item.get("id") != item_id
                    or not isinstance(item.get("type"), str) or item_id in hashes):
                raise NativeAnchorGap("native_anchor_item")
            hashes[item_id] = _item_hash(item)
        after = rollout.stat()
        if (after.st_size, after.st_mtime_ns) != (before.st_size, before.st_mtime_ns):
            raise NativeAnchorGap("native_anchor_projection")
        check()
        return {"turn_id": expected_turn_id, "turn_status": "inProgress", "item_hashes": hashes}
    except (sqlite3.Error, OSError, ValueError, TypeError, KeyError) as error:
        raise NativeAnchorGap("native_anchor_store") from error
    finally:
        if db is not None:
            db.rollback()
            db.close()
