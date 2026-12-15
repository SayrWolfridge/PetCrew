"""Event-driven, one-shot recovery of a clean MiMo Free quota failure."""
from datetime import datetime, timedelta
import hashlib
from pathlib import Path
import re
import sqlite3
import urllib.parse


OLD = {"providerID": "opencode", "id": "mimo-v2.6-flash-free"}
NEW = {"providerID": "opencode-go", "id": "mimo-v2.6-flash"}
CONTINUE = ("Continue the immediately preceding request in this session. Its first "
            "attempt stopped at the provider quota before doing work. Keep the original "
            "scope, permissions and acceptance checks. Do not repeat completed work.")


def _model(row, expected):
    return (isinstance(row, dict) and all(row.get(k) == v for k, v in expected.items())
            and row.get("variant") in (None, "default"))


def _data(payload, shape):
    data = payload.get("data") if isinstance(payload, dict) else None
    if not isinstance(data, shape):
        raise ValueError("Unexpected OpenCode V2 response")
    return data


def _clean_failure(rows, matches):
    if len(rows) < 3 or not all(isinstance(m, dict) for m in rows):
        return None
    idle, failed, user = rows[:3]  # native order=desc
    idle_error = idle.get("error")
    info = failed.get("error")
    if (idle.get("type") != "idle" or idle.get("outcome") != "failed"
            or not isinstance(idle_error, dict) or idle_error.get("type") != "provider.free-limit"
            or failed.get("type") != "assistant" or failed.get("finish") != "error" or not isinstance(info, dict)
            or info.get("type") != "provider.free-limit" or info.get("status", 429) != 429
            or not _model(failed.get("model"), OLD) or not isinstance(failed.get("id"), str)
            or not matches(failed["id"]) or user.get("type") != "user"
            or not isinstance(user.get("id"), str)):
        return None
    if failed.get("content") != [] or (failed.get("snapshot") or {}).get("files"):
        return None
    return idle.get("id"), failed["id"], user["id"]


def recover(record, *, binding, current, now, request, completion_id, state_dir):
    """Return True only for a confirmed admission (including duplicate delivery)."""
    if not isinstance(record, dict) or record.get("provider") != "opencode" or record.get("phase") != "failed":
        return False
    receipt = record.get("completion_id")
    if not isinstance(receipt, str) or not re.fullmatch(r"completion:[0-9a-f]{64}", receipt):
        return False
    owner = binding()
    if not owner or not current(record, owner):
        return False
    session = owner.get("opencode_session_id", "")
    if not re.fullmatch(r"ses[_a-zA-Z0-9-]{1,100}", session) or owner.get("_legacy_route"):
        return False
    digest = hashlib.sha256((owner["binding_id"] + "\0" + receipt).encode()).hexdigest()
    db = sqlite3.connect(Path(state_dir) / "quota-fallback.sqlite3", timeout=2)
    try:
        with db:
            db.execute("CREATE TABLE IF NOT EXISTS claim (key TEXT PRIMARY KEY, accepted INTEGER NOT NULL)")
        prior = db.execute("SELECT accepted FROM claim WHERE key=?", (digest,)).fetchone()
        if prior is not None:
            return prior == (1,)
        age = now - datetime.fromisoformat(record["completed_at"].replace("Z", "+00:00"))
        if not -timedelta(seconds=5) <= age <= timedelta(minutes=2):
            return False
        return _attempt(record, owner, session, digest, db, request, binding, completion_id)
    finally:
        db.close()


def _attempt(record, owner, session, digest, db, request, binding, completion_id):
    route = "/api/session/" + session
    location = "?" + urllib.parse.urlencode({"location[directory]": owner["workspace"]})
    meta = route + location
    match = lambda aid: completion_id(session, aid, "failed") == record["completion_id"]

    def head(*, switched=False):
        messages = _data(request("GET", route + "/message" + location + "&limit=4&order=desc"), list)
        if switched and messages and isinstance(messages[0], dict) and messages[0].get("type") == "model-switched":
            if not _model(messages[0].get("model"), NEW):
                return None
            messages = messages[1:]
        return _clean_failure(messages, match)

    def idle():
        return session not in _data(request("GET", "/api/session/active"), dict)

    def same_owner():
        fresh = binding()
        return fresh and all(fresh.get(k) == owner.get(k) for k in (
            "binding_id", "opencode_session_id", "workspace", "codex_thread_id", "after_cursor"))

    baseline = head()
    if not baseline:
        return False
    details = _data(request("GET", meta), dict)
    if (details.get("id") != session or details.get("parentID") is not None or details.get("revert") is not None
            or not _model(details.get("model"), OLD) or not idle()):
        return False
    for path in (route + "/inbox" + location, "/api/form" + location, "/api/permission/request" + location):
        rows = _data(request("GET", path), list)
        if path.startswith(route + "/inbox") and rows:
            return False
        if any(not isinstance(row, dict) or not isinstance(row.get("sessionID"), str)
               or row["sessionID"] == session for row in rows):
            return False
    models = _data(request("GET", "/api/model" + location), list)
    if not any(isinstance(m, dict) and m.get("providerID") == NEW["providerID"] and
               m.get("modelID") == NEW["id"] and m.get("enabled") is True and
               m.get("status") == "active" for m in models):
        return False
    if head() != baseline or not idle() or not _model(_data(request("GET", meta), dict).get("model"), OLD) or not same_owner():
        return False
    with db:
        claim = db.execute("INSERT OR IGNORE INTO claim VALUES (?,0)", (digest,))
    if claim.rowcount != 1:
        prior = db.execute("SELECT accepted FROM claim WHERE key=?", (digest,)).fetchone()
        return prior == (1,)

    # This is the existing native V2 transport's select-then-admit operation.
    # After claiming, any uncertain HTTP result permanently blocks another send.
    request("POST", route + "/model" + location, {"model": NEW})
    if head(switched=True) != baseline or not idle() or not _model(_data(request("GET", meta), dict).get("model"), NEW) or not same_owner():
        return False
    admission_id = "msg_" + digest[:24]
    admitted = _data(request("POST", route + "/prompt" + location, {
        "id": admission_id, "text": CONTINUE, "delivery": "queue",
    }), dict)
    if admitted.get("id") != admission_id:
        return False
    with db:
        db.execute("UPDATE claim SET accepted=1 WHERE key=?", (digest,))
    return True
