"""Pure normalization of pinned OpenCode V2 response objects into V1 views."""

from __future__ import annotations

import math

__all__ = ["V2ProtocolError", "model_ref", "session_view", "message_views"]

ERR_SESSION = "V2 session object is invalid"
ERR_MESSAGES = "V2 message list is invalid"
ERR_MESSAGE = "V2 message object is invalid"
ERR_MODEL = "V2 model reference is invalid"
ERR_TIME = "V2 time values are invalid"
ERR_FINISH = "V2 assistant finish reason is invalid"

SAFE_DIAGNOSTICS = frozenset(
    (
        ERR_SESSION,
        ERR_MESSAGES,
        ERR_MESSAGE,
        ERR_MODEL,
        ERR_TIME,
        ERR_FINISH,
    )
)

_ASSISTANT_FINISHES = frozenset(
    ("stop", "length", "tool-calls", "content-filter", "error", "unknown")
)
_SESSION_STAMP_KEYS = ("busy", "idle", "viewed", "archived")
_ASSISTANT_STAMP_KEYS = ("firstToken", "streamed", "completed")
_ABSENT = object()


class V2ProtocolError(RuntimeError):
    """Malformed V2 payload reported only through a fixed, content-free diagnostic."""


def _is_number(value: object) -> bool:
    if isinstance(value, bool):
        return False
    if isinstance(value, int):
        return True
    if isinstance(value, float):
        return math.isfinite(value)
    return False


def _timestamp(value: object) -> int | float:
    if not _is_number(value) or value < 0:
        raise V2ProtocolError(ERR_TIME)
    return value


def _optional_string(
    mapping: dict, key: str, error: str, *, allow_empty: bool = False
) -> object:
    raw = mapping.get(key, _ABSENT)
    if raw is _ABSENT or raw is None:
        return _ABSENT
    if not isinstance(raw, str) or (not allow_empty and not raw):
        raise V2ProtocolError(error)
    return raw


def _session_time(raw: object) -> dict:
    if not isinstance(raw, dict):
        raise V2ProtocolError(ERR_TIME)
    if "created" not in raw or "updated" not in raw:
        raise V2ProtocolError(ERR_TIME)
    view = {
        "created": _timestamp(raw["created"]),
        "updated": _timestamp(raw["updated"]),
    }
    for key in _SESSION_STAMP_KEYS:
        value = raw.get(key)
        if value is None:
            continue
        view[key] = _timestamp(value)
    return view


def _message_time(raw: object, optional_keys: tuple[str, ...]) -> dict:
    if not isinstance(raw, dict):
        raise V2ProtocolError(ERR_TIME)
    if "created" not in raw:
        raise V2ProtocolError(ERR_TIME)
    view = {"created": _timestamp(raw["created"])}
    for key in optional_keys:
        value = raw.get(key)
        if value is None:
            continue
        view[key] = _timestamp(value)
    completed = view.get("completed")
    if completed is not None and completed < view["created"]:
        raise V2ProtocolError(ERR_TIME)
    return view


def model_ref(value: object) -> dict:
    """Map one pinned V2 ModelRef object to the V1 provider/model identity."""
    if not isinstance(value, dict):
        raise V2ProtocolError(ERR_MODEL)
    keys = set(value)
    if keys - {"providerID", "id", "variant"} or not {"providerID", "id"} <= keys:
        raise V2ProtocolError(ERR_MODEL)
    provider_id = value["providerID"]
    model_id = value["id"]
    if not isinstance(provider_id, str) or not provider_id:
        raise V2ProtocolError(ERR_MODEL)
    if not isinstance(model_id, str) or not model_id:
        raise V2ProtocolError(ERR_MODEL)
    variant = value.get("variant")
    if variant is None:
        return {"providerID": provider_id, "modelID": model_id}
    if not isinstance(variant, str) or not variant:
        raise V2ProtocolError(ERR_MODEL)
    return {"providerID": provider_id, "modelID": model_id, "variant": variant}


def session_view(value: dict) -> dict:
    """Map one pinned V2 SessionInfo object to its V1-compatible view."""
    if not isinstance(value, dict):
        raise V2ProtocolError(ERR_SESSION)
    session_id = value.get("id")
    if not isinstance(session_id, str) or not session_id:
        raise V2ProtocolError(ERR_SESSION)
    location = value.get("location")
    if not isinstance(location, dict):
        raise V2ProtocolError(ERR_SESSION)
    directory = location.get("directory")
    if not isinstance(directory, str) or not directory:
        raise V2ProtocolError(ERR_SESSION)
    view = {"id": session_id, "directory": directory}
    for key, allow_empty in (
        ("title", True),
        ("parentID", False),
        ("projectID", False),
        ("agent", False),
    ):
        item = _optional_string(value, key, ERR_SESSION, allow_empty=allow_empty)
        if item is not _ABSENT:
            view[key] = item
    if value.get("time") is not None:
        view["time"] = _session_time(value["time"])
    if value.get("model") is not None:
        view["model"] = model_ref(value["model"])
    return view


def _user_parts(value: dict) -> list:
    text = value.get("text")
    if not isinstance(text, str):
        raise V2ProtocolError(ERR_MESSAGE)
    return [{"type": "text", "text": text}]


def _text_parts(value: dict) -> list:
    content = value.get("content")
    if not isinstance(content, list):
        raise V2ProtocolError(ERR_MESSAGE)
    parts = []
    for block in content:
        if not isinstance(block, dict):
            raise V2ProtocolError(ERR_MESSAGE)
        block_type = block.get("type")
        if not isinstance(block_type, str) or not block_type:
            raise V2ProtocolError(ERR_MESSAGE)
        if block_type != "text":
            continue
        text = block.get("text")
        if not isinstance(text, str):
            raise V2ProtocolError(ERR_MESSAGE)
        parts.append({"type": "text", "text": text})
    return parts


def _require_message_id(value: dict) -> str:
    message_id = value.get("id")
    if not isinstance(message_id, str) or not message_id:
        raise V2ProtocolError(ERR_MESSAGE)
    return message_id


def _require_message_time(value: dict) -> dict:
    raw = value.get("time")
    if "time" not in value or raw is None:
        raise V2ProtocolError(ERR_MESSAGE)
    return raw


def _user_info(session_id: str, value: dict) -> dict:
    message_id = _require_message_id(value)
    return {
        "id": message_id,
        "role": "user",
        "sessionID": session_id,
        "time": _message_time(_require_message_time(value), ()),
    }


def _assistant_info(session_id: str, value: dict) -> dict:
    message_id = _require_message_id(value)
    info = {
        "id": message_id,
        "role": "assistant",
        "sessionID": session_id,
        "time": _message_time(_require_message_time(value), _ASSISTANT_STAMP_KEYS),
    }
    agent = _optional_string(value, "agent", ERR_MESSAGE)
    if agent is not _ABSENT:
        info["agent"] = agent
    if value.get("model") is not None:
        info["model"] = model_ref(value["model"])
    finish = value.get("finish")
    if finish is not None:
        if not isinstance(finish, str) or finish not in _ASSISTANT_FINISHES:
            raise V2ProtocolError(ERR_FINISH)
        info["finish"] = finish
    error = value.get("error")
    if error is not None:
        if not isinstance(error, dict):
            raise V2ProtocolError(ERR_MESSAGE)
        info["error"] = {"type": "error"}
    return info


def _message_view(session_id: str, value: object) -> dict | None:
    if not isinstance(value, dict):
        raise V2ProtocolError(ERR_MESSAGE)
    kind = value.get("type")
    if not isinstance(kind, str) or not kind:
        raise V2ProtocolError(ERR_MESSAGE)
    if kind == "user":
        return {"info": _user_info(session_id, value), "parts": _user_parts(value)}
    if kind == "assistant":
        return {"info": _assistant_info(session_id, value), "parts": _text_parts(value)}
    return None


def message_views(session_id: str, values: list) -> list:
    """Map one ordered V2 message list to user/assistant V1 envelopes."""
    if not isinstance(session_id, str) or not session_id:
        raise V2ProtocolError(ERR_MESSAGES)
    if not isinstance(values, list):
        raise V2ProtocolError(ERR_MESSAGES)
    views = []
    for value in values:
        view = _message_view(session_id, value)
        if view is not None:
            views.append(view)
    return views
