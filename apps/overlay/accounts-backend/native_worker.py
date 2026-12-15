"""Private JSON-lines backend for PetCrew Accounts."""
from __future__ import annotations

import argparse
import copy
import hashlib
import json
import math
import os
from pathlib import Path
import re
import sys
import threading
import time
import uuid
import datetime as dt
import urllib.error
import urllib.request
from urllib.parse import urlsplit

from quota_engine import QuotaEngine
from xiaomi_session import save_cookie, load_cookie
import xiaomi_probe
from codex_manual import CodexManual, CodexManualError
import go_catalog


REQUEST_LIMIT = 32 * 1024
RESPONSE_LIMIT = 256 * 1024
CHAT_RESPONSE_LIMIT = 128 * 1024
SEED_LIMIT = 256 * 1024
CHAT_TIMEOUT = 20
GREETING = "Как дела?"

PROVIDERS = {
    "xiaomi-console": {
        "auth_id": "xiaomi-token-plan-sgp",
        "endpoint": "https://token-plan-sgp.xiaomimimo.com/v1/chat/completions",
        "header": "api-key",
        "models": (
            ("mimo-v2.6-pro", "MiMo V2.6 Pro"),
            ("mimo-v2.6-flash", "MiMo V2.6 Flash"),
            ("mimo-v2.5-pro", "MiMo V2.5 Pro"),
            ("mimo-v2.5", "MiMo V2.5"),
        ),
    },
    "opencode-go": {
        "auth_id": "opencode-go",
        "endpoint": "https://opencode.ai/zen/go/v1/chat/completions",
        "header": "Authorization",
    },
}

_ALLOWED_ACTIONS = frozenset({"snapshot", "refresh", "model_options", "set_model", "greet", "connect_xiaomi", "bind_xiaomi_key"})
_ID_RE = re.compile(r"^[A-Za-z0-9:._@+-]{1,256}$")
_SUBSCRIPTION_FIELDS = frozenset({
    "id", "service", "account", "users", "plan", "status", "event_kind", "event_date",
    "amount", "currency", "billing_period", "source_url", "observed_at", "source_kind", "notes",
    "manual_updated_at",
})
_REQUIRED_SUBSCRIPTION_FIELDS = _SUBSCRIPTION_FIELDS - {"manual_updated_at"}
_SERVICE_FAMILY = {"openai": "openai", "chatgpt": "openai", "chatgpt · codex": "openai", "codex": "openai"}
_QUOTA_ROW_FIELDS = frozenset({
    "id", "service", "account", "label", "plan", "source", "observed_at", "error_code", "windows",
    "period_ends_at", "plan_expired",
})
_QUOTA_WINDOW_FIELDS = frozenset({
    "label", "used", "limit", "remaining", "unit", "used_percent", "remaining_percent",
    "window_minutes", "resets_at", "reset_label",
})


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class WorkerError(Exception):
    def __init__(self, code):
        self.code = code


def _auth_path():
    root = Path(os.environ.get("XDG_DATA_HOME") or (Path.home() / ".local/share"))
    return root / "opencode" / "auth.json"


def _read_auth_profile(provider_id):
    """Return a single key in memory; never expose config data to an RPC result."""
    path = _auth_path()
    try:
        if path.stat().st_size > 1024 * 1024:
            return None
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError, UnicodeError):
        return None
    profile = data.get(provider_id) if isinstance(data, dict) else None
    key = profile.get("key") if isinstance(profile, dict) else None
    return key if isinstance(key, str) and key and len(key) <= 16_384 and "\x00" not in key else None


def _no_redirect_opener():
    return urllib.request.build_opener(NoRedirect())


class AccountWorker:
    def __init__(self, data_dir, *, engine=None, auth_reader=None, chat_sender=None, cookie_saver=None, codex_manual=None, go_catalog_reader=None):
        self.data_dir = Path(data_dir).resolve()
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.engine = engine or QuotaEngine(self.data_dir / "quotas.json", interval=300)
        self.auth_reader = auth_reader or _read_auth_profile
        self.chat_sender = chat_sender or self._send_chat
        self.go_catalog_reader = go_catalog_reader or go_catalog.fetch_catalogue
        self.codex_manual = codex_manual or CodexManual()
        self.codex_models = {}
        self.cookie_saver = cookie_saver or (lambda cookie: save_cookie(cookie, self.session_path))
        self.session_path = self.data_dir / "xiaomi-session.dpapi"
        self.selection_path = self.data_dir / "selected-models.json"
        self.subscription_path = self.data_dir / "subscriptions.json"
        self.binding_path = self.data_dir / "xiaomi-key-binding.json"
        self._models_lock = threading.RLock()
        self._binding_lock = threading.RLock()
        self.selected_models = self._load_selected_models()
        self.xiaomi_binding = self._load_xiaomi_binding()
        self._go_session_ids = {}
        self._go_catalog_cache = {}

    def start(self):
        self.engine.start()

    def stop(self):
        self.engine.stop()

    def _load_selected_models(self):
        try:
            if self.selection_path.stat().st_size > 128 * 1024:
                return {}
            value = json.loads(self.selection_path.read_text(encoding="utf-8"))
            if not isinstance(value, dict) or value.get("schema_version") != 1 or not isinstance(value.get("selected_models"), dict):
                return {}
            result = {}
            for account_id, model in value["selected_models"].items():
                if (isinstance(account_id, str) and _ID_RE.fullmatch(account_id) and isinstance(model, str)
                        and (model in self._all_models()
                             or (account_id.startswith("codex:") and 0 < len(model) <= 160)
                             or (re.fullmatch(r"go:[0-9a-f]{16}", account_id) and go_catalog.is_valid_model_id(model)))):
                    result[account_id] = model
            return result
        except (OSError, ValueError, UnicodeError):
            return {}

    @staticmethod
    def _all_models():
        return {model for provider in PROVIDERS.values() for model, _label in provider.get("models", ())}

    def _save_selected_models(self):
        self.data_dir.mkdir(parents=True, exist_ok=True)
        temp = self.selection_path.with_name(self.selection_path.name + ".tmp")
        body = {"schema_version": 1, "selected_models": dict(sorted(self.selected_models.items()))}
        temp.write_text(json.dumps(body, ensure_ascii=False, separators=(",", ":")), encoding="utf-8")
        os.replace(temp, self.selection_path)

    def _load_xiaomi_binding(self):
        try:
            if self.binding_path.stat().st_size > 4096:
                return None
            value = json.loads(self.binding_path.read_text(encoding="utf-8"))
            binding = value.get("binding") if isinstance(value, dict) and value.get("schema_version") == 1 else None
            if (isinstance(binding, dict) and set(binding) == {"account_id", "key_fingerprint"}
                    and isinstance(binding.get("account_id"), str) and _ID_RE.fullmatch(binding["account_id"])
                    and isinstance(binding.get("key_fingerprint"), str) and re.fullmatch(r"[0-9a-f]{64}", binding["key_fingerprint"])):
                return dict(binding)
        except (OSError, ValueError, UnicodeError):
            pass
        return None

    def _save_xiaomi_binding(self, account_id, fingerprint):
        temp = self.binding_path.with_name(self.binding_path.name + ".tmp")
        value = {"schema_version": 1, "binding": {"account_id": account_id, "key_fingerprint": fingerprint}}
        temp.write_text(json.dumps(value, separators=(",", ":")), encoding="utf-8")
        os.replace(temp, self.binding_path)

    def _row(self, account_id):
        if not isinstance(account_id, str) or not _ID_RE.fullmatch(account_id):
            raise WorkerError("invalid_account_id")
        row = next((item for item in self.engine.snapshot().get("accounts", [])
                    if isinstance(item, dict) and item.get("id") == account_id), None)
        if row is None:
            raise WorkerError("unknown_account")
        return row

    def _provider_for_row(self, row):
        return PROVIDERS.get(row.get("source"))

    def _matching_key(self, row):
        provider = self._provider_for_row(row)
        if provider is None:
            return None
        key = self.auth_reader(provider["auth_id"])
        if not isinstance(key, str) or not key:
            if row.get("source") == "opencode-go":
                self._go_catalog_cache.pop(row.get("id"), None)
            return None
        if row.get("source") == "opencode-go":
            account_id = row.get("id")
            digest = hashlib.sha256(key.encode("utf-8")).hexdigest()[:16]
            if row.get("id") != "go:" + digest or row.get("error_code") == "account_changed":
                self._go_catalog_cache.pop(account_id, None)
                return None
            cached = self._go_catalog_cache.get(account_id)
            if cached and (cached["account_id"] != account_id or cached["key_fingerprint"] != hashlib.sha256(key.encode("utf-8")).hexdigest()):
                self._go_catalog_cache.pop(account_id, None)
            return key
        if row.get("source") == "xiaomi-console":
            binding = self.xiaomi_binding
            if not self._healthy_xiaomi_row(row) or not binding or binding.get("account_id") != row.get("id"):
                return None
            fingerprint = hashlib.sha256(key.encode("utf-8")).hexdigest()
            return key if binding.get("key_fingerprint") == fingerprint else None
        return None

    def _healthy_xiaomi_row(self, row):
        if row.get("source") != "xiaomi-console" or row.get("error_code") is not None or not isinstance(row.get("observed_at"), str):
            return False
        cookie = load_cookie(self.session_path)
        if not cookie:
            return False
        try:
            normalized = xiaomi_probe.normalize_cookie(cookie)
            identity, _account = xiaomi_probe._identity(normalized)
        except (ValueError, KeyError, TypeError):
            return False
        return identity == row.get("id")

    def bind_xiaomi_key(self, account_id):
        row = self._row(account_id)
        if row.get("source") != "xiaomi-console" or not self._healthy_xiaomi_row(row):
            raise WorkerError("xiaomi_account_not_verified")
        key = self.auth_reader(PROVIDERS["xiaomi-console"]["auth_id"])
        if not isinstance(key, str) or not key:
            raise WorkerError("xiaomi_api_key_unavailable")
        fingerprint = hashlib.sha256(key.encode("utf-8")).hexdigest()
        with self._binding_lock:
            self._save_xiaomi_binding(account_id, fingerprint)
            self.xiaomi_binding = {"account_id": account_id, "key_fingerprint": fingerprint}
        return {"account_id": account_id, "bound": True}

    def _capability(self, row):
        source = row.get("source")
        if source == "codex-local":
            models = self.codex_models.get(row.get("id"), [])
            selected = self.selected_models.get(row.get("id"))
            ready = row.get("error_code") != "account_changed" and bool(selected and selected in {item["id"] for item in models})
            return {"refresh": True, "model_options": True, "greet": ready, "reason": None if ready else "codex_model_selection_required", "connect_xiaomi": False}
        if source in ("remote-ssh", "remote-profile-ssh"):
            return {"refresh": True, "greet": False, "reason": "remote_profile_route_unverified", "connect_xiaomi": False}
        if source == "xiaomi-console":
            can_bind = self._healthy_xiaomi_row(row) and self.auth_reader(PROVIDERS[source]["auth_id"]) is not None
            key = self._matching_key(row)
            has_cookie = load_cookie(self.session_path) is not None
            return {
                "refresh": True, "greet": bool(key), "reason": None if key else "xiaomi_account_binding_unverified",
                "connect_xiaomi": True, "bind_xiaomi_key": can_bind,
                "session_connected": has_cookie,
            }
        if source == "opencode-go":
            key = self._matching_key(row)
            reason = "account_identity_stale" if row.get("error_code") == "account_changed" else (None if key else "opencode_go_account_credential_unavailable")
            return {"refresh": True, "greet": bool(key), "reason": reason, "connect_xiaomi": False}
        if source == "subscription-register":
            return {"greet": False, "refresh": False, "reason": "quota_source_unbound", "connect_xiaomi": False}
        return {"refresh": False, "greet": False, "reason": "provider_unsupported", "connect_xiaomi": False}

    def _subscriptions(self):
        try:
            if self.subscription_path.stat().st_size > 1024 * 1024:
                return []
            value = json.loads(self.subscription_path.read_text(encoding="utf-8"))
            if not self._valid_subscription_dataset(value):
                return []
            return copy.deepcopy(value["subscriptions"])
        except (OSError, ValueError, UnicodeError):
            return []

    @staticmethod
    def _valid_time(value):
        if value is None:
            return True
        if not isinstance(value, str) or len(value) > 64:
            return False
        try:
            return dt.datetime.fromisoformat(value.replace("Z", "+00:00")).tzinfo is not None
        except ValueError:
            return False

    @classmethod
    def _valid_subscription_dataset(cls, value):
        if not isinstance(value, dict) or set(value) - {"schema_version", "subscriptions", "updated_at", "revision"}:
            return False
        rows = value.get("subscriptions")
        if value.get("schema_version") != 1 or not isinstance(rows, list) or len(rows) > 1000:
            return False
        if "updated_at" in value and not cls._valid_time(value["updated_at"]):
            return False
        if "revision" in value and (not isinstance(value["revision"], str) or len(value["revision"]) > 200):
            return False
        ids = set()
        for row in rows:
            if not isinstance(row, dict) or set(row) - _SUBSCRIPTION_FIELDS or not _REQUIRED_SUBSCRIPTION_FIELDS.issubset(row):
                return False
            identity = row.get("id")
            if (not isinstance(identity, str) or not identity or len(identity) > 128 or identity in ids
                    or not isinstance(row.get("service"), str) or not 0 < len(row["service"]) <= 120
                    or not isinstance(row.get("account"), str) or not 0 < len(row["account"]) <= 200):
                return False
            ids.add(identity)
            users = row.get("users")
            if not isinstance(users, list) or len(users) > 30 or any(not isinstance(user, str) or not user or len(user) > 100 for user in users):
                return False
            if (not isinstance(row.get("plan"), str) or len(row["plan"]) > 160
                    or not isinstance(row.get("notes"), str) or len(row["notes"]) > 2000):
                return False
            if row.get("status") not in {"active", "expired", "unknown"} or row.get("event_kind") not in {"renews", "ends", "unknown"}:
                return False
            event_date = row.get("event_date")
            if event_date is not None:
                try:
                    dt.date.fromisoformat(event_date)
                except (TypeError, ValueError):
                    return False
            if (row["event_kind"] == "unknown") != (event_date is None):
                return False
            amount, currency = row.get("amount"), row.get("currency")
            if amount is not None:
                try:
                    if isinstance(amount, bool) or not isinstance(amount, (int, float)) or not math.isfinite(amount) or amount < 0:
                        return False
                except (OverflowError, ValueError):
                    return False
            if currency is not None and (not isinstance(currency, str) or not re.fullmatch(r"[A-Z]{3}", currency)):
                return False
            if (amount is None) != (currency is None):
                return False
            if row.get("billing_period") not in {"month", "year", "other", "unknown"}:
                return False
            source_url = row.get("source_url")
            if source_url is not None:
                if not isinstance(source_url, str) or len(source_url) > 2048:
                    return False
                try:
                    parsed = urlsplit(source_url)
                except ValueError:
                    return False
                if parsed.scheme not in {"http", "https"} or not parsed.hostname or parsed.username or parsed.password:
                    return False
            if not cls._valid_time(row.get("observed_at")) or row.get("source_kind") not in {"browser", "account", "manual"}:
                return False
            if "manual_updated_at" in row and not cls._valid_time(row["manual_updated_at"]):
                return False
        return True

    @staticmethod
    def _account_family(row):
        return "openai" if any(isinstance(value, str) and _SERVICE_FAMILY.get(value.casefold()) == "openai"
                                for value in (row.get("service"), row.get("label"))) else None

    def _project_subscriptions(self, rows, accounts):
        projected = []
        additional = []
        for record in rows:
            row = copy.deepcopy(record)
            service = record.get("service")
            family = _SERVICE_FAMILY.get(service.casefold()) if isinstance(service, str) else None
            matches = [account for account in accounts
                       if family and self._account_family(account) == family
                       and isinstance(account.get("account"), str) and account["account"] == record.get("account")]
            if len(matches) == 1:
                row["account_id"] = matches[0]["id"]
            else:
                synthetic_id = "subscription:" + record["id"]
                row["account_id"] = synthetic_id
                additional.append({
                    "id": synthetic_id, "service": record["service"], "account": record["account"],
                    "label": record.get("plan") or record["service"], "plan": record.get("plan") or "",
                    "source": "subscription-register", "observed_at": None,
                    "error_code": "quota_source_unbound", "windows": [],
                })
            projected.append(row)
        return projected, additional

    def snapshot(self):
        current = self.engine.snapshot()
        rows = current.get("accounts", [])
        active_go_ids = {row.get("id") for row in rows if isinstance(row, dict) and row.get("source") == "opencode-go"}
        for account_id in tuple(self._go_catalog_cache):
            if account_id not in active_go_ids:
                self._go_catalog_cache.pop(account_id, None)
        subscriptions, additional = self._project_subscriptions(self._subscriptions(), rows)
        rows = copy.deepcopy(rows) + additional
        current["accounts"] = rows
        current["subscriptions"] = subscriptions
        current["capabilities"] = {row["id"]: self._capability(row) for row in rows if isinstance(row, dict) and isinstance(row.get("id"), str)}
        with self._models_lock:
            current["selected_models"] = dict(self.selected_models)
        current["refreshing_accounts"] = list(current.get("refreshing_accounts", []))
        current["refresh_seconds"] = 300
        return current

    def refresh(self, account_id=None):
        try:
            result = self.engine.refresh(account_id)
        except KeyError:
            raise WorkerError("unknown_account") from None
        except ValueError:
            raise WorkerError("invalid_account_id") from None
        return result

    def model_options(self, account_id):
        row = self._row(account_id)
        if row.get("source") == "codex-local":
            try:
                models = self.codex_manual.model_options(row.get("account"), row.get("id"))
            except CodexManualError as exc:
                self.codex_models.pop(account_id, None)
                raise WorkerError(exc.code) from None
            self.codex_models[account_id] = models
            return {"account_id": account_id, "models": copy.deepcopy(models)}
        if row.get("source") == "opencode-go":
            return self._reload_go_catalogue(row)
        provider = self._provider_for_row(row)
        if provider is None:
            return {"account_id": account_id, "models": []}
        return {"account_id": account_id, "models": [{"id": model, "label": label} for model, label in provider["models"]]}

    def set_model(self, account_id, model):
        row = self._row(account_id)
        provider = self._provider_for_row(row)
        if row.get("source") == "codex-local":
            allowed = {item["id"] for item in self.codex_models.get(account_id, [])}
        elif row.get("source") == "opencode-go":
            catalogue = self._current_go_catalogue(row, load_if_missing=True)
            allowed = {item["id"] for item in catalogue["models"]}
        else:
            allowed = {item[0] for item in provider["models"]} if provider else set()
        if not isinstance(model, str) or model not in allowed:
            raise WorkerError("model_not_allowed")
        with self._models_lock:
            previous = self.selected_models.get(account_id)
            self.selected_models[account_id] = model
            try:
                self._save_selected_models()
            except OSError:
                if previous is None:
                    self.selected_models.pop(account_id, None)
                else:
                    self.selected_models[account_id] = previous
                raise WorkerError("model_selection_save_failed") from None
        return {"account_id": account_id, "model": model}

    def _go_session_id(self, account_id):
        return self._go_session_ids.setdefault(account_id, str(uuid.uuid4()))

    def _current_go_catalogue(self, row, *, load_if_missing):
        account_id = row["id"]
        key = self._matching_key(row)
        if not key:
            self._go_catalog_cache.pop(account_id, None)
            raise WorkerError(self._capability(row).get("reason") or "opencode_go_account_credential_unavailable")
        fingerprint = hashlib.sha256(key.encode("utf-8")).hexdigest()
        cached = self._go_catalog_cache.get(account_id)
        if cached and (cached["account_id"] != account_id or cached["key_fingerprint"] != fingerprint):
            self._go_catalog_cache.pop(account_id, None)
            cached = None
        if cached:
            return cached
        if load_if_missing:
            return self._reload_go_catalogue(row, key=key)
        raise WorkerError("opencode_go_catalog_not_loaded")

    def _reload_go_catalogue(self, row, *, key=None):
        account_id = row["id"]
        key = key or self._matching_key(row)
        if not key:
            self._go_catalog_cache.pop(account_id, None)
            raise WorkerError(self._capability(row).get("reason") or "opencode_go_account_credential_unavailable")
        fingerprint = hashlib.sha256(key.encode("utf-8")).hexdigest()
        previous = self._go_catalog_cache.get(account_id)
        if previous and (previous["account_id"] != account_id or previous["key_fingerprint"] != fingerprint):
            self._go_catalog_cache.pop(account_id, None)
            previous = None
        try:
            models = self.go_catalog_reader(key, self._go_session_id(account_id))
            # Keep validation at this trust boundary even for injected readers.
            if isinstance(models, dict):
                models = go_catalog.validate_catalogue(models)
            elif isinstance(models, list):
                models = go_catalog.validate_catalogue({"data": models})
            else:
                raise go_catalog.GoCatalogError("opencode_go_catalog_invalid")
            current = {"account_id": account_id, "key_fingerprint": fingerprint, "models": copy.deepcopy(models)}
            self._go_catalog_cache[account_id] = current
            return {"account_id": account_id, "models": copy.deepcopy(models)}
        except go_catalog.GoCatalogError as exc:
            if previous and previous.get("key_fingerprint") == fingerprint:
                raise WorkerError(exc.code) from None
            raise WorkerError(exc.code) from None

    def _send_chat(self, endpoint, headers, body):
        request = urllib.request.Request(endpoint, data=body, headers=headers, method="POST")
        deadline = time.monotonic() + CHAT_TIMEOUT
        try:
            with _no_redirect_opener().open(request, timeout=CHAT_TIMEOUT) as response:
                chunks = []
                size = 0
                while True:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise WorkerError("provider_timeout")
                    raw_response = getattr(getattr(response, "fp", None), "raw", None)
                    sock = getattr(raw_response, "_sock", None)
                    if sock is not None:
                        sock.settimeout(remaining)
                    reader = getattr(response, "read1", None) or response.read
                    chunk = reader(min(16 * 1024, CHAT_RESPONSE_LIMIT + 1 - size))
                    if not chunk:
                        break
                    chunks.append(chunk)
                    size += len(chunk)
                    if size > CHAT_RESPONSE_LIMIT:
                        raise WorkerError("provider_response_too_large")
            raw = b"".join(chunks)
        except WorkerError:
            raise
        except urllib.error.HTTPError as exc:
            if 300 <= exc.code < 400:
                raise WorkerError("provider_redirect_refused") from None
            raise WorkerError("provider_request_failed") from None
        except TimeoutError:
            raise WorkerError("provider_timeout") from None
        except urllib.error.URLError as exc:
            raise WorkerError("provider_timeout" if isinstance(exc.reason, TimeoutError) else "provider_request_failed") from None
        except OSError:
            raise WorkerError("provider_request_failed") from None
        try:
            value = json.loads(raw.decode("utf-8"))
            text, truncated = self._assistant_text(value)
        except (ValueError, KeyError, IndexError, TypeError, UnicodeError):
            raise WorkerError("provider_response_invalid") from None
        if not text and truncated:
            return ""
        if not text or len(text) > 16_384 or "\x00" in text:
            raise WorkerError("provider_response_invalid")
        return text

    @staticmethod
    def _assistant_text(value):
        if not isinstance(value, dict):
            raise WorkerError("provider_response_invalid")
        choices = value.get("choices")
        if isinstance(choices, list) and choices:
            choice = choices[0]
            message = choice.get("message") if isinstance(choice, dict) else None
            content = message.get("content") if isinstance(message, dict) else None
            text = content if isinstance(content, str) else AccountWorker._text_blocks(content)
            return text, isinstance(choice, dict) and choice.get("finish_reason") == "length"
        output = value.get("output")
        if isinstance(output, list):
            pieces = []
            for item in output:
                if not isinstance(item, dict) or item.get("type") != "message" or item.get("role") != "assistant":
                    continue
                content = item.get("content")
                if isinstance(content, list):
                    pieces.extend(part["text"] for part in content if isinstance(part, dict) and part.get("type") == "output_text" and isinstance(part.get("text"), str))
            if pieces:
                return "".join(pieces), False
        content = value.get("content")
        if isinstance(content, list):
            pieces = [part["text"] for part in content if isinstance(part, dict) and part.get("type") == "text" and isinstance(part.get("text"), str)]
            if pieces:
                return "".join(pieces), False
        raise WorkerError("provider_response_invalid")

    @staticmethod
    def _text_blocks(content):
        if not isinstance(content, list):
            raise WorkerError("provider_response_invalid")
        return "".join(part["text"] for part in content if isinstance(part, dict) and part.get("type") == "text" and isinstance(part.get("text"), str))

    def greet(self, account_id):
        row = self._row(account_id)
        source = row.get("source")
        if source == "codex-local":
            if row.get("error_code") == "account_changed":
                raise WorkerError("account_identity_stale")
            try:
                with self._models_lock:
                    model = self.selected_models.get(account_id)
                if not model:
                    raise WorkerError("model_not_selected")
                response = self.codex_manual.greet(row.get("account"), row.get("id"), model)
            except CodexManualError as exc:
                raise WorkerError(exc.code) from None
            finally:
                self._request_usage_refresh(account_id)
            return {"account_id": account_id, "text": GREETING, "response": response}
        provider = self._provider_for_row(row)
        if provider is None:
            raise WorkerError("provider_route_unavailable")
        key = self._matching_key(row)
        if not key:
            raise WorkerError(self._capability(row).get("reason") or "provider_credential_unavailable")
        with self._models_lock:
            model = self.selected_models.get(account_id)
        if source == "opencode-go":
            catalogue = self._current_go_catalogue(row, load_if_missing=True)
            allowed = {item["id"] for item in catalogue["models"]}
        else:
            allowed = {item[0] for item in provider["models"]}
        if not model or model not in allowed:
            raise WorkerError("model_not_selected")

        headers = {"Accept": "application/json", "Content-Type": "application/json", "User-Agent": "PetCrew-Accounts/0.1"}
        endpoint = provider["endpoint"]
        if source == "opencode-go":
            headers["x-opencode-session"] = self._go_session_id(account_id)
            route = self._go_model_route(model)
            if route == "responses":
                endpoint = "https://opencode.ai/zen/go/v1/responses"
                headers["Authorization"] = "Bearer " + key
                body_value = {"model": model, "input": GREETING, "max_output_tokens": 64, "stream": False, "store": False}
            elif route == "messages":
                endpoint = "https://opencode.ai/zen/go/v1/messages"
                headers["x-api-key"] = key
                headers["anthropic-version"] = "2023-06-01"
                body_value = {"model": model, "messages": [{"role": "user", "content": GREETING}], "max_tokens": 64, "stream": False}
            else:
                headers["Authorization"] = "Bearer " + key
                body_value = {"model": model, "messages": [{"role": "user", "content": GREETING}], "max_tokens": 64, "stream": False}
        elif provider["header"] == "Authorization":
            headers["Authorization"] = "Bearer " + key
            body_value = {"model": model, "messages": [{"role": "user", "content": GREETING}], "max_tokens": 64, "stream": False}
        else:
            headers[provider["header"]] = key
            body_value = {"model": model, "messages": [{"role": "user", "content": GREETING}], "max_completion_tokens": 64, "stream": False}
        request_body = json.dumps(body_value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        try:
            response = self.chat_sender(endpoint, headers, request_body)
        finally:
            # Usage reads remain an explicit consequence of this one manual request.
            self._request_usage_refresh(account_id)
        return {"account_id": account_id, "text": GREETING, "response": response}

    @staticmethod
    def _go_model_route(model):
        if model.startswith(("gpt-", "grok-", "muse-spark-")):
            return "responses"
        if model.startswith(("claude-", "minimax-", "qwen")):
            return "messages"
        if model.startswith(("glm-", "kimi-", "longcat-", "step-", "deepseek-", "mimo-", "hy")) or model == "space-bunny":
            return "chat"
        raise WorkerError("provider_model_route_unverified")

    def _request_usage_refresh(self, account_id):
        try:
            result = self.engine.refresh(account_id)
        except Exception:
            return
        delay = result.get("refresh_deferred_seconds") if isinstance(result, dict) else None
        if not isinstance(delay, int) or delay <= 0:
            return

        def delayed_refresh():
            if self.engine.stop_event.wait(min(delay, 60)):
                return
            try:
                self.engine.refresh(account_id)
            except Exception:
                pass

        threading.Thread(target=delayed_refresh, daemon=True, name="post-greeting-usage-refresh").start()

    def connect_xiaomi(self, cookie):
        if not isinstance(cookie, str) or not cookie or len(cookie) > 16_384:
            raise WorkerError("invalid_cookie")
        try:
            self.cookie_saver(cookie)
        except Exception:
            raise WorkerError("xiaomi_session_save_failed") from None
        try:
            result = self.engine.refresh_source("xiaomi-console")
            delay = result.get("refresh_deferred_seconds") if isinstance(result, dict) else None
            if isinstance(delay, int) and delay > 0:
                threading.Thread(target=self._delayed_source_refresh, args=(delay,), daemon=True, name="post-xiaomi-connect-usage-refresh").start()
        except Exception:
            pass
        return True

    def _delayed_source_refresh(self, delay):
        if self.engine.stop_event.wait(min(delay, 60)):
            return
        try:
            self.engine.refresh_source("xiaomi-console")
        except Exception:
            pass

    def _import_seed(self, seed_path):
        """Import the fixed normalized seed only when each private destination is absent."""
        source = Path(seed_path).resolve()
        try:
            if source.name != "accounts-import.json" or source.stat().st_size > SEED_LIMIT:
                return
            value = json.loads(source.read_text(encoding="utf-8"))
        except (OSError, ValueError, UnicodeError):
            return
        if not isinstance(value, dict) or set(value) != {"schema_version", "subscriptions", "quotas"} or value.get("schema_version") != 1:
            return
        subscriptions = value.get("subscriptions")
        quota = value.get("quotas")
        if not self._valid_subscription_dataset(subscriptions) or not self._valid_quota_snapshot(quota):
            return
        if not self.subscription_path.exists():
            self._atomic_json_write(self.subscription_path, subscriptions)
        if not self.engine.path.exists():
            self._atomic_json_write(self.engine.path, quota)
            with self.engine.lock:
                self.engine.state.update({
                    "schema_version": 1,
                    "refresh_seconds": 300,
                    "attempted_at": quota.get("attempted_at"),
                    "source_attempted_at": quota.get("source_attempted_at", {}),
                    "accounts": copy.deepcopy(quota["accounts"]),
                    "refreshing": False,
                })

    @staticmethod
    def _atomic_json_write(path, value):
        path.parent.mkdir(parents=True, exist_ok=True)
        temp = path.with_name(path.name + ".tmp")
        temp.write_text(json.dumps(value, ensure_ascii=False, allow_nan=False), encoding="utf-8")
        os.replace(temp, path)

    @staticmethod
    def _valid_quota_snapshot(value):
        if not isinstance(value, dict) or value.get("schema_version") != 1:
            return False
        allowed = {"schema_version", "refresh_seconds", "attempted_at", "source_attempted_at", "accounts", "refreshing"}
        if set(value) - allowed or not isinstance(value.get("accounts"), list) or len(value["accounts"]) > 2000:
            return False
        interval = value.get("refresh_seconds", 300)
        if isinstance(interval, bool) or not isinstance(interval, (int, float)) or not math.isfinite(interval) or interval < 1 or interval > 86400:
            return False
        if "refreshing" in value and not isinstance(value["refreshing"], bool):
            return False
        if not AccountWorker._valid_time(value.get("attempted_at")):
            return False
        attempted = value.get("source_attempted_at", {})
        if not isinstance(attempted, dict) or len(attempted) > 32 or any(not isinstance(k, str) or not AccountWorker._valid_time(v) for k, v in attempted.items()):
            return False
        allowed_sources = {"codex-local", "remote-ssh", "opencode-go", "remote-profile-ssh", "xiaomi-console"}
        seen = set()
        for row in value["accounts"]:
            if not isinstance(row, dict) or not isinstance(row.get("id"), str) or not row["id"] or len(row["id"]) > 256:
                return False
            if set(row) - _QUOTA_ROW_FIELDS:
                return False
            if row["id"] in seen or row.get("source") not in allowed_sources:
                return False
            seen.add(row["id"])
            if any(not isinstance(row.get(key), str) or len(row[key]) > 512 for key in ("service", "account", "label", "plan")):
                return False
            if not AccountWorker._valid_time(row.get("observed_at")):
                return False
            if row.get("error_code") is not None and not isinstance(row.get("error_code"), str):
                return False
            if "period_ends_at" in row and not AccountWorker._valid_time(row["period_ends_at"]):
                return False
            if "plan_expired" in row and not isinstance(row["plan_expired"], bool):
                return False
            if not isinstance(row.get("windows"), list) or len(row["windows"]) > 20:
                return False
            for window in row["windows"]:
                if not isinstance(window, dict) or set(window) - _QUOTA_WINDOW_FIELDS or not isinstance(window.get("label"), str):
                    return False
                if len(window["label"]) > 160:
                    return False
                for number in ("used", "limit", "remaining", "used_percent", "remaining_percent", "window_minutes"):
                    item = window.get(number)
                    if item is not None:
                        try:
                            if isinstance(item, bool) or not isinstance(item, (int, float)) or not math.isfinite(item):
                                return False
                        except (OverflowError, ValueError):
                            return False
                if window.get("unit") is not None and (not isinstance(window["unit"], str) or len(window["unit"]) > 32):
                    return False
                if window.get("reset_label") is not None and (not isinstance(window["reset_label"], str) or len(window["reset_label"]) > 80):
                    return False
                if "resets_at" in window and not AccountWorker._valid_time(window["resets_at"]):
                    return False
        return True

    def dispatch(self, action, request):
        if action == "snapshot":
            return self.snapshot()
        if action == "refresh":
            return self.refresh(request.get("account_id"))
        if action == "model_options":
            return self.model_options(request.get("account_id"))
        if action == "set_model":
            return self.set_model(request.get("account_id"), request.get("model"))
        if action == "greet":
            return self.greet(request.get("account_id"))
        if action == "connect_xiaomi":
            return self.connect_xiaomi(request.get("cookie"))
        if action == "bind_xiaomi_key":
            return self.bind_xiaomi_key(request.get("account_id"))
        raise WorkerError("unknown_action")


def _error_for_request(value, code):
    request_id = value.get("id") if isinstance(value, dict) else None
    if not isinstance(request_id, str) or not _ID_RE.fullmatch(request_id):
        request_id = None
    return {"id": request_id, "ok": False, "error": code}


def process_line(line, worker):
    if len(line) > REQUEST_LIMIT:
        return {"id": None, "ok": False, "error": "request_too_large"}
    try:
        value = json.loads(line.decode("utf-8"))
    except (ValueError, UnicodeError):
        return {"id": None, "ok": False, "error": "invalid_json"}
    if not isinstance(value, dict):
        return _error_for_request(None, "invalid_request")
    request_id = value.get("id")
    if not isinstance(request_id, str) or not _ID_RE.fullmatch(request_id):
        return _error_for_request(value, "invalid_request_id")
    action = value.get("action")
    if action not in _ALLOWED_ACTIONS:
        return {"id": request_id, "ok": False, "error": "unknown_action"}
    allowed_fields = {"id", "action"}
    if action in {"refresh", "model_options", "set_model", "greet"}:
        allowed_fields.add("account_id")
    if action == "bind_xiaomi_key":
        allowed_fields.add("account_id")
    if action == "set_model":
        allowed_fields.add("model")
    if action == "connect_xiaomi":
        allowed_fields.add("cookie")
    if set(value) - allowed_fields:
        return {"id": request_id, "ok": False, "error": "unknown_field"}
    try:
        result = worker.dispatch(action, value)
        response = {"id": request_id, "ok": True, "result": result}
    except WorkerError as exc:
        response = {"id": request_id, "ok": False, "error": exc.code}
    except KeyError:
        response = {"id": request_id, "ok": False, "error": "unknown_account"}
    except ValueError:
        response = {"id": request_id, "ok": False, "error": "invalid_request"}
    except Exception:
        response = {"id": request_id, "ok": False, "error": "request_failed"}
    try:
        encoded = json.dumps(response, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")
    except (ValueError, TypeError):
        return {"id": request_id, "ok": False, "error": "invalid_response"}
    if len(encoded) > RESPONSE_LIMIT:
        return {"id": request_id, "ok": False, "error": "response_too_large"}
    return response


def serve(stdin=None, stdout=None, worker=None):
    stdin = stdin or sys.stdin.buffer
    stdout = stdout or sys.stdout.buffer
    if worker is None:
        raise ValueError("worker_required")
    worker.start()
    try:
        while True:
            line = stdin.readline(REQUEST_LIMIT + 2)
            if not line:
                break
            if len(line) > REQUEST_LIMIT and not line.endswith(b"\n"):
                while True:
                    tail = stdin.readline(4096)
                    if not tail or tail.endswith(b"\n"):
                        break
            response = process_line(line, worker)
            encoded = json.dumps(response, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")
            if len(encoded) > RESPONSE_LIMIT:
                encoded = b'{"id":null,"ok":false,"error":"response_too_large"}'
            stdout.write(encoded + b"\n")
            stdout.flush()
    finally:
        worker.stop()


def main(argv=None):
    parser = argparse.ArgumentParser(add_help=True)
    parser.add_argument("--data-dir", required=True)
    parser.add_argument("--seed")
    args = parser.parse_args(argv)
    worker = AccountWorker(args.data_dir)
    if args.seed:
        worker._import_seed(args.seed)
    serve(worker=worker)


if __name__ == "__main__":
    main()
