"""Shared HTTP reporter adapter; runtime import is deferred until first request."""
from __future__ import annotations

import copy
import uuid
from functools import lru_cache
from typing import Any, Callable


@lru_cache(maxsize=1)
def _runtime():
    import petcrew_status_runtime
    return petcrew_status_runtime


def _identity(arguments: Any, params: dict[str, Any]) -> tuple[str | None, str | None]:
    if not isinstance(arguments, dict):
        return None, "invalid_arguments"
    if "session_id" in arguments:
        value = arguments.get("session_id")
        if not isinstance(value, str) or not value.strip() or len(value) > 300:
            return None, "invalid_identity"
        if not _runtime().stable_id(value, ""):
            return None, "invalid_identity"
        return value, None
    metadata = params.get("_meta")
    thread_id = metadata.get("openai/threadId") if isinstance(metadata, dict) else None
    if isinstance(thread_id, str) and len(thread_id) <= 300:
        try:
            parsed = uuid.UUID(thread_id)
        except (ValueError, AttributeError):
            parsed = None
        if parsed is not None and str(parsed) == thread_id.lower():
            return thread_id, None
    return None, "missing_identity"


def create_handler(
    reporter: Callable[[dict[str, Any]], bool] | None = None,
) -> Callable[[Any], dict[str, Any] | None]:
    runtime = _runtime()
    report = reporter or runtime.post_event

    def handle(message: Any) -> dict[str, Any] | None:
        if not isinstance(message, dict):
            return runtime.handle_rpc(message, reporter=report)
        if message.get("method") == "tools/list":
            response = runtime.handle_rpc(message, reporter=report)
            if response is None or not isinstance(response.get("result"), dict):
                return response
            copied_response = copy.deepcopy(response)
            tools = copied_response["result"].get("tools")
            if isinstance(tools, list):
                for tool in tools:
                    if isinstance(tool, dict) and tool.get("name") == runtime.TOOL_NAME:
                        schema = tool.get("inputSchema")
                        properties = schema.get("properties") if isinstance(schema, dict) else None
                        session = properties.get("session_id") if isinstance(properties, dict) else None
                        if isinstance(session, dict):
                            session["description"] = (
                                "Stable caller identity for this report; required when caller metadata is unavailable."
                            )
            return copied_response
        if message.get("method") != "tools/call":
            return runtime.handle_rpc(message, reporter=report)
        params = message.get("params")
        if not isinstance(params, dict) or params.get("name") != runtime.TOOL_NAME:
            return runtime.handle_rpc(message, reporter=report)
        arguments = params.get("arguments", {})
        identity, error = _identity(arguments, params)
        if error:
            return runtime._rpc_result(
                message.get("id"),
                {"content": [{"type": "text", "text": "В статусе укажите действительный session_id или передайте идентификатор чата в метаданных вызова."}],
                 "structuredContent": {"delivered": False}, "isError": True},
            )
        copied = copy.deepcopy(message)
        copied["params"]["arguments"] = {
            **copied["params"].get("arguments", {}), "session_id": identity,
        }
        return runtime.handle_rpc(copied, reporter=report)

    return handle
