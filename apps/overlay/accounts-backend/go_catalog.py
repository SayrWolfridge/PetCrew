"""Bounded reader for the authenticated OpenCode Go model catalogue."""
from __future__ import annotations

import json
import re
import time
import urllib.error
import urllib.request


ENDPOINT = "https://opencode.ai/zen/go/v1/models"
USER_AGENT = "PetCrew-Accounts/0.1"
TIMEOUT = 15
RESPONSE_LIMIT = 256 * 1024
MODEL_LIMIT = 256
_MODEL_ID = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$")


def is_valid_model_id(model_id: str) -> bool:
    return isinstance(model_id, str) and _MODEL_ID.fullmatch(model_id) is not None


class GoCatalogError(Exception):
    def __init__(self, code: str):
        self.code = code


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def _label(model_id: str) -> str:
    """Make a useful display label while preserving the provider-owned ID."""
    return model_id.replace("-", " ").replace("_", " ").strip()


def validate_catalogue(value):
    """Validate the OpenAI-compatible data envelope and return unique entries."""
    if not isinstance(value, dict) or not isinstance(value.get("data"), list):
        raise GoCatalogError("opencode_go_catalog_invalid")
    rows = value["data"]
    if len(rows) > MODEL_LIMIT:
        raise GoCatalogError("opencode_go_catalog_too_many_models")
    result = []
    seen = set()
    for row in rows:
        if not isinstance(row, dict):
            raise GoCatalogError("opencode_go_catalog_invalid")
        model_id = row.get("id")
        if not is_valid_model_id(model_id):
            raise GoCatalogError("opencode_go_catalog_invalid")
        if model_id in seen:
            continue
        seen.add(model_id)
        result.append({"id": model_id, "label": _label(model_id)})
    return result


def fetch_catalogue(key: str, session_id: str):
    headers = {
        "Accept": "application/json",
        "Authorization": "Bearer " + key,
        "User-Agent": USER_AGENT,
        "x-opencode-session": session_id,
    }
    request = urllib.request.Request(ENDPOINT, headers=headers, method="GET")
    deadline = time.monotonic() + TIMEOUT
    try:
        with urllib.request.build_opener(NoRedirect()).open(request, timeout=TIMEOUT) as response:
            chunks = []
            size = 0
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise GoCatalogError("opencode_go_catalog_timeout")
                raw_response = getattr(getattr(response, "fp", None), "raw", None)
                sock = getattr(raw_response, "_sock", None)
                if sock is not None:
                    sock.settimeout(remaining)
                reader = getattr(response, "read1", None) or response.read
                chunk = reader(min(16 * 1024, RESPONSE_LIMIT + 1 - size))
                if not chunk:
                    break
                chunks.append(chunk)
                size += len(chunk)
                if size > RESPONSE_LIMIT:
                    raise GoCatalogError("opencode_go_catalog_too_large")
        raw = b"".join(chunks)
    except GoCatalogError:
        raise
    except urllib.error.HTTPError as exc:
        if 300 <= exc.code < 400:
            raise GoCatalogError("opencode_go_catalog_redirect_refused") from None
        raise GoCatalogError("opencode_go_catalog_request_failed") from None
    except TimeoutError:
        raise GoCatalogError("opencode_go_catalog_timeout") from None
    except urllib.error.URLError as exc:
        code = "opencode_go_catalog_timeout" if isinstance(exc.reason, TimeoutError) else "opencode_go_catalog_request_failed"
        raise GoCatalogError(code) from None
    except OSError:
        raise GoCatalogError("opencode_go_catalog_request_failed") from None
    try:
        value = json.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeError):
        raise GoCatalogError("opencode_go_catalog_invalid") from None
    return validate_catalogue(value)
