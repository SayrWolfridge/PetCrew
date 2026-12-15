"""Pinned injectable HTTP compatibility layer for existing V1 Bridge request calls."""

from __future__ import annotations

import json
import math
import re
import urllib.parse
from typing import Any

from opencode_v2 import V2ProtocolError, message_views, session_view

__all__ = ["V2Transport", "V2ProtocolError"]

MAX_PAGES = 200
MAX_ROWS = 20000
SESSION_PAGE_SIZE = 100

ERR_RAW = "V2 raw request is unavailable"
ERR_METHOD = "V2 request method is unsupported"
ERR_PATH = "V2 request path is unsupported"
ERR_WORKSPACE = "V2 request workspace is required"
ERR_BODY = "V2 request body is invalid"
ERR_ID = "V2 request identifier is invalid"
ERR_LIMIT = "V2 request limit is invalid"
ERR_SHAPE = "V2 response shape is invalid"
ERR_CURSOR = "V2 response cursor is invalid"
ERR_PAGES = "V2 pagination limit exceeded"
ERR_BUDGET = "V2 response byte budget exceeded"
ERR_EMPTY = "V2 empty response was expected"
ERR_MODEL = "V2 model selection is invalid"
ERR_PROMPT = "V2 prompt parts are invalid"
ERR_FORM_MISSING = "V2 pending form was not found"
ERR_PERMISSION_MISSING = "V2 pending permission was not found"
ERR_FORM_ANSWER = "V2 form answer is invalid"
ERR_FORM_UNSUPPORTED = "V2 form answer is unsupported"

SAFE_DIAGNOSTICS = frozenset(
    (
        ERR_RAW,
        ERR_METHOD,
        ERR_PATH,
        ERR_WORKSPACE,
        ERR_BODY,
        ERR_ID,
        ERR_LIMIT,
        ERR_SHAPE,
        ERR_CURSOR,
        ERR_PAGES,
        ERR_BUDGET,
        ERR_EMPTY,
        ERR_MODEL,
        ERR_PROMPT,
        ERR_FORM_MISSING,
        ERR_PERMISSION_MISSING,
        ERR_FORM_ANSWER,
        ERR_FORM_UNSUPPORTED,
    )
)

_METHODS = frozenset({"GET", "POST", "DELETE"})
_SESSION_ID = re.compile(r"ses[A-Za-z0-9._~-]{1,197}")
_TOKEN = re.compile(r"[A-Za-z0-9._~-]{1,200}")
_POSITIVE_INT = re.compile(r"[0-9]{1,7}")
_INTEGER = re.compile(r"[+-]?[0-9]{1,18}")
_FORM_FIELD_TYPES = frozenset({"string", "number", "integer", "boolean", "multiselect"})
_FORM_OPS = frozenset({"eq", "neq"})


def _require_workspace(workspace: object) -> str:
    if not isinstance(workspace, str) or not workspace:
        raise V2ProtocolError(ERR_WORKSPACE)
    return workspace


def _session_id(value: object) -> str:
    if not isinstance(value, str) or _SESSION_ID.fullmatch(value) is None:
        raise V2ProtocolError(ERR_ID)
    return value


def _token(value: object) -> str:
    if not isinstance(value, str) or _TOKEN.fullmatch(value) is None:
        raise V2ProtocolError(ERR_ID)
    return value


def _limit(params: dict) -> int | None:
    raw = params.get("limit")
    if raw is None:
        return None
    if not isinstance(raw, str) or _POSITIVE_INT.fullmatch(raw) is None:
        raise V2ProtocolError(ERR_LIMIT)
    value = int(raw)
    if value < 1 or value > MAX_ROWS:
        raise V2ProtocolError(ERR_LIMIT)
    return value


def _page(payload: object) -> tuple[list, dict]:
    if not isinstance(payload, dict):
        raise V2ProtocolError(ERR_SHAPE)
    data = payload.get("data")
    cursor = payload.get("cursor")
    if not isinstance(data, list) or not isinstance(cursor, dict):
        raise V2ProtocolError(ERR_SHAPE)
    for item in data:
        if not isinstance(item, dict):
            raise V2ProtocolError(ERR_SHAPE)
    return data, cursor


def _located_data(payload: object) -> list:
    if not isinstance(payload, dict):
        raise V2ProtocolError(ERR_SHAPE)
    data = payload.get("data")
    if not isinstance(data, list):
        raise V2ProtocolError(ERR_SHAPE)
    for item in data:
        if not isinstance(item, dict):
            raise V2ProtocolError(ERR_SHAPE)
    return data


def _expect_204(payload: object) -> None:
    if payload is not None:
        raise V2ProtocolError(ERR_EMPTY)


def _expect_optional_empty(payload: object) -> None:
    if payload is None or (isinstance(payload, dict) and not payload):
        return
    raise V2ProtocolError(ERR_SHAPE)


def _encoded_size(value: object) -> int:
    return len(json.dumps(value, ensure_ascii=False).encode("utf-8"))


def _model_wire(value: object) -> dict:
    if not isinstance(value, dict):
        raise V2ProtocolError(ERR_MODEL)
    keys = set(value)
    if keys - {"providerID", "modelID", "variant"} or not {"providerID", "modelID"} <= keys:
        raise V2ProtocolError(ERR_MODEL)
    provider_id = value["providerID"]
    model_id = value["modelID"]
    if not isinstance(provider_id, str) or not provider_id:
        raise V2ProtocolError(ERR_MODEL)
    if not isinstance(model_id, str) or not model_id:
        raise V2ProtocolError(ERR_MODEL)
    variant = value.get("variant")
    if variant is None:
        return {"providerID": provider_id, "id": model_id}
    if not isinstance(variant, str) or not variant:
        raise V2ProtocolError(ERR_MODEL)
    return {"providerID": provider_id, "id": model_id, "variant": variant}


def _parts_text(parts: object) -> str:
    if not isinstance(parts, list) or not parts:
        raise V2ProtocolError(ERR_PROMPT)
    texts = []
    for part in parts:
        if not isinstance(part, dict) or part.get("type") != "text":
            raise V2ProtocolError(ERR_PROMPT)
        text = part.get("text")
        if not isinstance(text, str):
            raise V2ProtocolError(ERR_PROMPT)
        texts.append(text)
    return "".join(texts)


def _options(value: object) -> list:
    if not isinstance(value, list):
        raise V2ProtocolError(ERR_SHAPE)
    normalized = []
    for option in value:
        if not isinstance(option, dict):
            raise V2ProtocolError(ERR_SHAPE)
        option_value = option.get("value")
        label = option.get("label")
        if not isinstance(option_value, str) or not isinstance(label, str):
            raise V2ProtocolError(ERR_SHAPE)
        entry = {"value": option_value, "label": label}
        description = option.get("description")
        if description is not None:
            if not isinstance(description, str):
                raise V2ProtocolError(ERR_SHAPE)
            entry["description"] = description
        normalized.append(entry)
    return normalized


def _default(value: object) -> object:
    if isinstance(value, str) or isinstance(value, bool):
        return value
    if isinstance(value, int) and not isinstance(value, bool):
        return value
    if isinstance(value, float):
        if not math.isfinite(value):
            raise V2ProtocolError(ERR_SHAPE)
        return value
    if isinstance(value, list):
        if not all(isinstance(item, str) for item in value):
            raise V2ProtocolError(ERR_SHAPE)
        return list(value)
    raise V2ProtocolError(ERR_SHAPE)


def _when(value: object) -> list:
    if not isinstance(value, list):
        raise V2ProtocolError(ERR_SHAPE)
    normalized = []
    for rule in value:
        if not isinstance(rule, dict):
            raise V2ProtocolError(ERR_SHAPE)
        key = rule.get("key")
        op = rule.get("op")
        rule_value = rule.get("value")
        if not isinstance(key, str) or not key or op not in _FORM_OPS:
            raise V2ProtocolError(ERR_SHAPE)
        if not isinstance(rule_value, (str, int, float, bool)):
            raise V2ProtocolError(ERR_SHAPE)
        if isinstance(rule_value, float) and not math.isfinite(rule_value):
            raise V2ProtocolError(ERR_SHAPE)
        normalized.append({"key": key, "op": op, "value": rule_value})
    return normalized


def _form_field(field: dict) -> dict:
    key = field.get("key")
    field_type = field.get("type")
    if not isinstance(key, str) or not key:
        raise V2ProtocolError(ERR_SHAPE)
    if not isinstance(field_type, str) or not field_type:
        raise V2ProtocolError(ERR_SHAPE)
    entry: dict[str, Any] = {"key": key, "type": field_type}
    for attr in ("title", "description"):
        value = field.get(attr)
        if value is None:
            continue
        if not isinstance(value, str):
            raise V2ProtocolError(ERR_SHAPE)
        entry[attr] = value
    required = field.get("required")
    if required is not None:
        if not isinstance(required, bool):
            raise V2ProtocolError(ERR_SHAPE)
        entry["required"] = required
    options = field.get("options")
    if options is not None:
        entry["options"] = _options(options)
    default = field.get("default")
    if default is not None:
        entry["default"] = _default(default)
    for attr in ("minItems", "maxItems"):
        value = field.get(attr)
        if value is None:
            continue
        if not isinstance(value, int) or isinstance(value, bool) or value < 0:
            raise V2ProtocolError(ERR_SHAPE)
        entry[attr] = value
    custom = field.get("custom")
    if custom is not None:
        if not isinstance(custom, bool):
            raise V2ProtocolError(ERR_SHAPE)
        entry["custom"] = custom
    when = field.get("when")
    if when is not None:
        entry["when"] = _when(when)
    url = field.get("url")
    if url is not None:
        if not isinstance(url, str):
            raise V2ProtocolError(ERR_SHAPE)
        entry["url"] = url
    return entry


def _form_fields(form: dict) -> list:
    fields = form.get("fields")
    if not isinstance(fields, list):
        raise V2ProtocolError(ERR_SHAPE)
    visible = []
    for field in fields:
        if not isinstance(field, dict):
            raise V2ProtocolError(ERR_SHAPE)
        if field.get("hidden") is True:
            continue
        visible.append(_form_field(field))
    return visible


def _question_view(form: dict) -> dict:
    form_id = form.get("id")
    session_id = form.get("sessionID")
    if not isinstance(form_id, str) or _TOKEN.fullmatch(form_id) is None:
        raise V2ProtocolError(ERR_SHAPE)
    if not isinstance(session_id, str) or not session_id:
        raise V2ProtocolError(ERR_SHAPE)
    title = form.get("title")
    if title is None:
        title = ""
    elif not isinstance(title, str):
        raise V2ProtocolError(ERR_SHAPE)
    return {
        "id": form_id,
        "sessionID": session_id,
        "title": title,
        "fields": _form_fields(form),
    }


def _permission_view(item: dict) -> dict:
    request_id = item.get("id")
    session_id = item.get("sessionID")
    action = item.get("action")
    if not isinstance(request_id, str) or _TOKEN.fullmatch(request_id) is None:
        raise V2ProtocolError(ERR_SHAPE)
    if not isinstance(session_id, str) or not session_id:
        raise V2ProtocolError(ERR_SHAPE)
    if not isinstance(action, str) or not action:
        raise V2ProtocolError(ERR_SHAPE)
    resources = item.get("resources")
    if not isinstance(resources, list) or not all(
        isinstance(resource, str) for resource in resources
    ):
        raise V2ProtocolError(ERR_SHAPE)
    view: dict[str, Any] = {
        "id": request_id,
        "sessionID": session_id,
        "action": action,
        "resources": list(resources),
    }
    message = item.get("message")
    if message is not None:
        if not isinstance(message, str):
            raise V2ProtocolError(ERR_SHAPE)
        view["message"] = message
    source = item.get("source")
    if source is not None:
        if not isinstance(source, dict):
            raise V2ProtocolError(ERR_SHAPE)
        parts = {}
        for attr in ("type", "messageID", "id"):
            value = source.get(attr)
            if value is None:
                continue
            if not isinstance(value, str):
                raise V2ProtocolError(ERR_SHAPE)
            parts[attr] = value
        if parts:
            view["source"] = parts
    return view


def _option_value(field: dict, raw: str) -> str:
    options = field.get("options")
    if not isinstance(options, list):
        raise V2ProtocolError(ERR_SHAPE)
    matches: set = set()
    for option in options:
        if raw == option["label"] or raw == option["value"]:
            matches.add(option["value"])
    if len(matches) == 1:
        return next(iter(matches))
    if not matches and field.get("custom") is True:
        return raw
    raise V2ProtocolError(ERR_FORM_ANSWER)


def _single(raw: object) -> str:
    if not isinstance(raw, list) or len(raw) != 1 or not isinstance(raw[0], str):
        raise V2ProtocolError(ERR_FORM_ANSWER)
    return raw[0]


def _form_answer(fields: list, answers: object) -> dict:
    if not isinstance(answers, list):
        raise V2ProtocolError(ERR_FORM_ANSWER)
    for field in fields:
        if field.get("when") is not None or field["type"] not in _FORM_FIELD_TYPES:
            raise V2ProtocolError(ERR_FORM_UNSUPPORTED)
    if len(answers) != len(fields):
        raise V2ProtocolError(ERR_FORM_ANSWER)
    answer: dict[str, Any] = {}
    for field, raw in zip(fields, answers):
        key = field["key"]
        field_type = field["type"]
        if field_type == "multiselect":
            if not isinstance(raw, list):
                raise V2ProtocolError(ERR_FORM_ANSWER)
            values = [_option_value(field, item) if isinstance(item, str) else None for item in raw]
            if any(value is None for value in values):
                raise V2ProtocolError(ERR_FORM_ANSWER)
            minimum = field.get("minItems")
            maximum = field.get("maxItems")
            if minimum is not None and len(values) < minimum:
                raise V2ProtocolError(ERR_FORM_ANSWER)
            if maximum is not None and len(values) > maximum:
                raise V2ProtocolError(ERR_FORM_ANSWER)
            if not values and field.get("required") is True:
                raise V2ProtocolError(ERR_FORM_ANSWER)
            answer[key] = values
            continue
        text = _single(raw)
        if field_type == "string":
            if field.get("required") is True and text == "":
                raise V2ProtocolError(ERR_FORM_ANSWER)
            if field.get("options") is None:
                answer[key] = text
            else:
                answer[key] = _option_value(field, text)
        elif field_type == "integer":
            if _INTEGER.fullmatch(text) is None:
                raise V2ProtocolError(ERR_FORM_ANSWER)
            answer[key] = int(text)
        elif field_type == "number":
            try:
                value = float(text)
            except ValueError as error:
                raise V2ProtocolError(ERR_FORM_ANSWER) from error
            if not math.isfinite(value):
                raise V2ProtocolError(ERR_FORM_ANSWER)
            answer[key] = value
        elif field_type == "boolean":
            lowered = text.lower()
            if lowered not in ("true", "false"):
                raise V2ProtocolError(ERR_FORM_ANSWER)
            answer[key] = lowered == "true"
        else:
            raise V2ProtocolError(ERR_FORM_UNSUPPORTED)
    return answer


def _active_directory(entry: dict) -> str | None:
    for holder in (entry.get("metadata"), entry.get("location")):
        if holder is None:
            continue
        if not isinstance(holder, dict):
            raise V2ProtocolError(ERR_SHAPE)
        directory = holder.get("directory")
        if directory is None:
            continue
        if not isinstance(directory, str):
            raise V2ProtocolError(ERR_SHAPE)
        return directory
    return None


class V2Transport:
    """Map V1-shaped request calls onto pinned V2 routes through an injected raw sender."""

    def __init__(self, raw_request: Any) -> None:
        if not callable(raw_request):
            raise V2ProtocolError(ERR_RAW)
        self._raw_request = raw_request

    def request(
        self,
        method: str,
        path: str,
        *,
        workspace: str | None = None,
        body: dict | None = None,
        timeout: float = 30.0,
        max_bytes: int | None = None,
    ) -> Any:
        """Send one V1-shaped call as its pinned V2 request and return the normalized result."""
        if not isinstance(method, str) or method.upper() not in _METHODS:
            raise V2ProtocolError(ERR_METHOD)
        if not isinstance(path, str) or not path.startswith("/"):
            raise V2ProtocolError(ERR_PATH)
        if not callable(self._raw_request):
            raise V2ProtocolError(ERR_RAW)
        split = urllib.parse.urlsplit(path)
        if split.scheme or split.netloc or split.fragment:
            raise V2ProtocolError(ERR_PATH)
        segments = [segment for segment in split.path.split("/") if segment]
        params = dict(urllib.parse.parse_qsl(split.query, keep_blank_values=True))
        return self._dispatch(
            method.upper(),
            segments,
            params,
            workspace=workspace,
            body=body,
            timeout=timeout,
            max_bytes=max_bytes,
        )

    def _call(
        self,
        method: str,
        path: str,
        *,
        workspace: str | None,
        body: dict | None,
        timeout: float,
        max_bytes: int | None,
    ) -> Any:
        return self._raw_request(
            method,
            path,
            workspace=workspace,
            body=body,
            timeout=timeout,
            max_bytes=max_bytes,
        )

    def _dispatch(
        self,
        method: str,
        segments: list,
        params: dict,
        *,
        workspace: str | None,
        body: dict | None,
        timeout: float,
        max_bytes: int | None,
    ) -> Any:
        if not segments:
            raise V2ProtocolError(ERR_PATH)
        head = segments[0]
        if head == "session":
            return self._dispatch_session(
                method,
                segments,
                params,
                workspace=workspace,
                body=body,
                timeout=timeout,
                max_bytes=max_bytes,
            )
        if head in {"question", "permission"}:
            if len(segments) == 1 and method == "GET":
                if head == "question":
                    return self._list_questions(workspace, timeout, max_bytes)
                return self._list_permissions(workspace, timeout, max_bytes)
            if len(segments) == 3 and segments[2] == "reply" and method == "POST":
                request_id = _token(segments[1])
                if head == "question":
                    return self._reply_question(
                        request_id, body, workspace, timeout, max_bytes
                    )
                return self._reply_permission(
                    request_id, body, workspace, timeout, max_bytes
                )
        raise V2ProtocolError(ERR_PATH)

    def _dispatch_session(
        self,
        method: str,
        segments: list,
        params: dict,
        *,
        workspace: str | None,
        body: dict | None,
        timeout: float,
        max_bytes: int | None,
    ) -> Any:
        if len(segments) == 1:
            if method == "GET":
                return self._list_sessions(workspace, timeout, max_bytes)
            if method == "POST":
                return self._create_session(workspace, body, timeout, max_bytes)
            raise V2ProtocolError(ERR_PATH)
        if segments[1] == "status":
            if len(segments) != 2 or method != "GET":
                raise V2ProtocolError(ERR_PATH)
            return self._session_status(workspace, timeout, max_bytes)
        session_id = _session_id(segments[1])
        if len(segments) == 2:
            if method == "GET":
                return self._get_session(session_id, workspace, timeout, max_bytes)
            if method == "DELETE":
                return self._delete_session(session_id, workspace, timeout, max_bytes)
            raise V2ProtocolError(ERR_PATH)
        if len(segments) == 3 and method == "GET" and segments[2] == "message":
            return self._list_messages(
                session_id, params, workspace, timeout, max_bytes
            )
        if len(segments) == 3 and method == "POST" and segments[2] == "prompt_async":
            return self._prompt_async(session_id, body, workspace, timeout, max_bytes)
        if len(segments) == 3 and method == "POST" and segments[2] == "abort":
            if body is not None and body != {}:
                raise V2ProtocolError(ERR_BODY)
            return self._abort(session_id, workspace, timeout, max_bytes)
        raise V2ProtocolError(ERR_PATH)

    def _list_sessions(
        self, workspace: str | None, timeout: float, max_bytes: int | None
    ) -> list:
        directory = _require_workspace(workspace)
        rows: list = []
        running_bytes = 2
        cursor: str | None = None
        seen: set = set()
        pages = 0
        while True:
            if pages >= MAX_PAGES:
                raise V2ProtocolError(ERR_PAGES)
            query = {
                "directory": directory,
                "limit": str(SESSION_PAGE_SIZE),
            }
            if cursor is None:
                query["order"] = "asc"
            else:
                query["cursor"] = cursor
            payload = self._call(
                "GET",
                "/api/session?" + urllib.parse.urlencode(query),
                workspace=workspace,
                body=None,
                timeout=timeout,
                max_bytes=max_bytes,
            )
            data, cursor_object = _page(payload)
            pages += 1
            if len(rows) + len(data) > MAX_ROWS:
                raise V2ProtocolError(ERR_PAGES)
            for item in data:
                row = session_view(item)
                if rows:
                    running_bytes += 2
                rows.append(row)
                if max_bytes is not None:
                    running_bytes += _encoded_size(row)
                    if running_bytes > max_bytes:
                        raise V2ProtocolError(ERR_BUDGET)
            if max_bytes is not None and running_bytes > max_bytes:
                raise V2ProtocolError(ERR_BUDGET)
            next_cursor = cursor_object.get("next")
            if next_cursor is None or next_cursor == "":
                break
            if not isinstance(next_cursor, str):
                raise V2ProtocolError(ERR_CURSOR)
            if next_cursor in seen:
                raise V2ProtocolError(ERR_CURSOR)
            seen.add(next_cursor)
            cursor = next_cursor
        if max_bytes is not None and running_bytes > max_bytes:
            raise V2ProtocolError(ERR_BUDGET)
        return rows

    def _create_session(
        self,
        workspace: str | None,
        body: object,
        timeout: float,
        max_bytes: int | None,
    ) -> dict:
        directory = _require_workspace(workspace)
        if not isinstance(body, dict):
            raise V2ProtocolError(ERR_BODY)
        if set(body) - {"title", "agent", "model"}:
            raise V2ProtocolError(ERR_BODY)
        wire: dict[str, Any] = {"location": {"directory": directory}}
        title = body.get("title")
        if title is not None:
            if not isinstance(title, str):
                raise V2ProtocolError(ERR_BODY)
            wire["title"] = title
        agent = body.get("agent")
        if agent is not None:
            if not isinstance(agent, str) or not agent:
                raise V2ProtocolError(ERR_BODY)
            wire["agent"] = agent
        if body.get("model") is not None:
            wire["model"] = _model_wire(body["model"])
        payload = self._call(
            "POST",
            "/api/session",
            workspace=workspace,
            body=wire,
            timeout=timeout,
            max_bytes=max_bytes,
        )
        if not isinstance(payload, dict) or not isinstance(payload.get("data"), dict):
            raise V2ProtocolError(ERR_SHAPE)
        return session_view(payload["data"])

    def _get_session(
        self,
        session_id: str,
        workspace: str | None,
        timeout: float,
        max_bytes: int | None,
    ) -> dict:
        payload = self._call(
            "GET",
            f"/api/session/{session_id}",
            workspace=workspace,
            body=None,
            timeout=timeout,
            max_bytes=max_bytes,
        )
        if not isinstance(payload, dict) or not isinstance(payload.get("data"), dict):
            raise V2ProtocolError(ERR_SHAPE)
        return session_view(payload["data"])

    def _delete_session(
        self,
        session_id: str,
        workspace: str | None,
        timeout: float,
        max_bytes: int | None,
    ) -> None:
        payload = self._call(
            "DELETE",
            f"/api/session/{session_id}",
            workspace=workspace,
            body=None,
            timeout=timeout,
            max_bytes=max_bytes,
        )
        _expect_optional_empty(payload)
        return None

    def _session_status(
        self, workspace: str | None, timeout: float, max_bytes: int | None
    ) -> dict:
        directory = _require_workspace(workspace)
        payload = self._call(
            "GET",
            "/api/session/active",
            workspace=workspace,
            body=None,
            timeout=timeout,
            max_bytes=max_bytes,
        )
        if not isinstance(payload, dict) or not isinstance(payload.get("data"), dict):
            raise V2ProtocolError(ERR_SHAPE)
        active = payload["data"]
        scoped: dict = {}
        unscoped: dict = {}
        for session_id, entry in active.items():
            if not isinstance(session_id, str) or not isinstance(entry, dict):
                raise V2ProtocolError(ERR_SHAPE)
            if entry.get("type") != "running":
                continue
            entry_directory = _active_directory(entry)
            if entry_directory is None:
                unscoped[session_id] = entry
            elif entry_directory == directory:
                scoped[session_id] = entry
        if unscoped:
            known = {row["id"] for row in self._list_sessions(workspace, timeout, max_bytes)}
            for session_id in unscoped:
                if session_id in known:
                    scoped[session_id] = unscoped[session_id]
        return {session_id: {"type": "busy"} for session_id in scoped}

    def _list_messages(
        self,
        session_id: str,
        params: dict,
        workspace: str | None,
        timeout: float,
        max_bytes: int | None,
    ) -> list:
        limit = _limit(params)
        views: list = []
        running_bytes = 2
        raw_rows = 0
        retained_raw = 0
        cursor: str | None = None
        seen: set = set()
        pages = 0
        while True:
            if pages >= MAX_PAGES:
                raise V2ProtocolError(ERR_PAGES)
            query = {}
            if limit is not None:
                remaining = limit - retained_raw
                if remaining <= 0:
                    break
                query["limit"] = str(remaining)
            if cursor is None:
                query["order"] = "asc" if limit is None else "desc"
            else:
                query["cursor"] = cursor
            payload = self._call(
                "GET",
                f"/api/session/{session_id}/message?" + urllib.parse.urlencode(query),
                workspace=workspace,
                body=None,
                timeout=timeout,
                max_bytes=max_bytes,
            )
            data, cursor_object = _page(payload)
            pages += 1
            if raw_rows + len(data) > MAX_ROWS:
                raise V2ProtocolError(ERR_PAGES)
            raw_rows += len(data)
            if limit is not None:
                room = limit - retained_raw
                take = data[:room] if room < len(data) else data
            else:
                take = data
            retained_raw += len(take)
            page_views = message_views(session_id, take)
            for index, view in enumerate(page_views):
                if views or index > 0:
                    running_bytes += 2
                views.append(view)
                if max_bytes is not None:
                    running_bytes += _encoded_size(view)
                    if running_bytes > max_bytes:
                        raise V2ProtocolError(ERR_BUDGET)
            del payload, data, take, page_views
            next_cursor = cursor_object.get("next")
            if next_cursor is None or next_cursor == "":
                break
            if not isinstance(next_cursor, str):
                raise V2ProtocolError(ERR_CURSOR)
            if next_cursor in seen:
                raise V2ProtocolError(ERR_CURSOR)
            if limit is not None and retained_raw >= limit:
                break
            seen.add(next_cursor)
            cursor = next_cursor
        if limit is not None:
            views.reverse()
        if max_bytes is not None and running_bytes > max_bytes:
            raise V2ProtocolError(ERR_BUDGET)
        return views

    def _prompt_async(
        self,
        session_id: str,
        body: object,
        workspace: str | None,
        timeout: float,
        max_bytes: int | None,
    ) -> Any:
        if not isinstance(body, dict):
            raise V2ProtocolError(ERR_BODY)
        if set(body) - {"agent", "model", "parts"}:
            raise V2ProtocolError(ERR_BODY)
        agent = body.get("agent")
        if agent is not None and (not isinstance(agent, str) or not agent):
            raise V2ProtocolError(ERR_BODY)
        model = None
        if body.get("model") is not None:
            model = _model_wire(body["model"])
        text = _parts_text(body.get("parts"))
        if agent is not None:
            payload = self._call(
                "POST",
                f"/api/session/{session_id}/agent",
                workspace=workspace,
                body={"agent": agent},
                timeout=timeout,
                max_bytes=max_bytes,
            )
            _expect_204(payload)
        if model is not None:
            payload = self._call(
                "POST",
                f"/api/session/{session_id}/model",
                workspace=workspace,
                body={"model": model},
                timeout=timeout,
                max_bytes=max_bytes,
            )
            _expect_204(payload)
        payload = self._call(
            "POST",
            f"/api/session/{session_id}/prompt",
            workspace=workspace,
            body={"text": text},
            timeout=timeout,
            max_bytes=max_bytes,
        )
        if not isinstance(payload, dict) or not isinstance(payload.get("data"), dict):
            raise V2ProtocolError(ERR_SHAPE)
        return payload["data"]

    def _abort(
        self,
        session_id: str,
        workspace: str | None,
        timeout: float,
        max_bytes: int | None,
    ) -> bool:
        payload = self._call(
            "POST",
            f"/api/session/{session_id}/interrupt",
            workspace=workspace,
            body=None,
            timeout=timeout,
            max_bytes=max_bytes,
        )
        if not isinstance(payload, dict):
            raise V2ProtocolError(ERR_SHAPE)
        interrupted = payload.get("interrupted")
        if not isinstance(interrupted, bool):
            raise V2ProtocolError(ERR_SHAPE)
        return interrupted

    def _raw_pending_forms(
        self, workspace: str | None, timeout: float, max_bytes: int | None
    ) -> list:
        directory = _require_workspace(workspace)
        payload = self._call(
            "GET",
            "/api/form?" + urllib.parse.urlencode({"location[directory]": directory}),
            workspace=workspace,
            body=None,
            timeout=timeout,
            max_bytes=max_bytes,
        )
        rows = []
        for item in _located_data(payload):
            state = item.get("state")
            if state is not None:
                if not isinstance(state, dict):
                    raise V2ProtocolError(ERR_SHAPE)
                if state.get("status") != "pending":
                    continue
            rows.append(item)
        return rows

    def _pending_forms(
        self, workspace: str | None, timeout: float, max_bytes: int | None
    ) -> list:
        return [
            _question_view(form)
            for form in self._raw_pending_forms(workspace, timeout, max_bytes)
        ]

    def _list_questions(
        self, workspace: str | None, timeout: float, max_bytes: int | None
    ) -> list:
        return self._pending_forms(workspace, timeout, max_bytes)

    def _list_permissions(
        self, workspace: str | None, timeout: float, max_bytes: int | None
    ) -> list:
        directory = _require_workspace(workspace)
        payload = self._call(
            "GET",
            "/api/permission/request?"
            + urllib.parse.urlencode({"location[directory]": directory}),
            workspace=workspace,
            body=None,
            timeout=timeout,
            max_bytes=max_bytes,
        )
        return [_permission_view(item) for item in _located_data(payload)]

    def _reply_permission(
        self,
        request_id: str,
        body: object,
        workspace: str | None,
        timeout: float,
        max_bytes: int | None,
    ) -> bool:
        if not isinstance(body, dict) or set(body) - {"reply", "message"}:
            raise V2ProtocolError(ERR_BODY)
        decision = body.get("reply")
        if decision not in {"once", "reject"}:
            raise V2ProtocolError(ERR_BODY)
        message = body.get("message")
        if message is not None and not isinstance(message, str):
            raise V2ProtocolError(ERR_BODY)
        pending = self._list_permissions(workspace, timeout, max_bytes)
        matches = [item for item in pending if item["id"] == request_id]
        if len(matches) != 1:
            raise V2ProtocolError(ERR_PERMISSION_MISSING)
        session_id = _session_id(matches[0]["sessionID"])
        wire: dict[str, Any] = {"decision": decision}
        if message is not None:
            wire["message"] = message
        payload = self._call(
            "POST",
            f"/api/session/{session_id}/permission/{request_id}/reply",
            workspace=workspace,
            body=wire,
            timeout=timeout,
            max_bytes=max_bytes,
        )
        _expect_204(payload)
        return True

    def _reply_question(
        self,
        request_id: str,
        body: object,
        workspace: str | None,
        timeout: float,
        max_bytes: int | None,
    ) -> bool:
        if not isinstance(body, dict) or set(body) != {"answers"}:
            raise V2ProtocolError(ERR_BODY)
        matches = [
            form
            for form in self._raw_pending_forms(workspace, timeout, max_bytes)
            if form.get("id") == request_id
        ]
        if len(matches) != 1:
            raise V2ProtocolError(ERR_FORM_MISSING)
        question = _question_view(matches[0])
        for field in matches[0]["fields"]:
            if field.get("hidden") is True and field.get("required") is True:
                raise V2ProtocolError(ERR_FORM_UNSUPPORTED)
        answer = _form_answer(question["fields"], body["answers"])
        payload = self._call(
            "POST",
            f"/api/session/{_session_id(question['sessionID'])}/form/{request_id}/reply",
            workspace=workspace,
            body={"answer": answer},
            timeout=timeout,
            max_bytes=max_bytes,
        )
        _expect_204(payload)
        return True
