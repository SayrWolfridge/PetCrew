"""Official local Codex App Server catalog and one-turn manual greeting."""
from __future__ import annotations

import json
import os
from pathlib import Path
import queue
import subprocess
import tempfile
import threading
import time
from contextlib import contextmanager

from codex_probe import executable


GREETING = "Как дела?"
MAX_SECONDS = 35
MAX_LINE = 1024 * 1024


class CodexManualError(Exception):
    def __init__(self, code):
        self.code = code


def _account_metadata(value):
    account = value.get("account") if isinstance(value, dict) else None
    if not isinstance(account, dict) or account.get("type") != "chatgpt":
        raise CodexManualError("codex_account_identity_unavailable")
    email = account.get("email")
    if not isinstance(email, str) or not email or len(email) > 320:
        raise CodexManualError("codex_account_identity_unavailable")
    if not isinstance(account.get("planType"), str):
        raise CodexManualError("codex_account_identity_unavailable")
    return dict(account)


def _account_identity(value, quota, expected_row_id):
    account = _account_metadata(value)
    email = account["email"]
    quota_account_id = quota.get("accountId") if isinstance(quota, dict) else None
    if not isinstance(quota_account_id, str) or not quota_account_id or len(quota_account_id) > 256:
        raise CodexManualError("codex_account_identity_unavailable")
    if expected_row_id != "codex:" + quota_account_id:
        raise CodexManualError("account_identity_changed")
    return email, quota_account_id


def _assistant_text(item):
    if not isinstance(item, dict):
        return None
    # App Server ThreadItem discriminators are camel-case. Only final assistant
    # messages are surfaced; tool, reasoning, user, and other items are ignored.
    if item.get("type") not in {"agentMessage", "assistantMessage"}:
        return None
    text = item.get("text")
    if not isinstance(text, str) or not text or len(text) > 16_384 or "\x00" in text:
        return None
    return text


class _Session:
    def __init__(self, process, deadline):
        self.process = process
        self.deadline = deadline
        self.messages = queue.Queue()
        self.deferred = []
        self.closed = False
        self._next_id = 1
        self._reader = threading.Thread(target=self._read, daemon=True)
        self._reader.start()

    def _read(self):
        try:
            while True:
                line = self.process.stdout.readline(MAX_LINE + 1)
                if not line:
                    break
                if len(line.encode("utf-8", "replace")) > MAX_LINE:
                    self.messages.put({"_overflow": True})
                    return
                try:
                    value = json.loads(line)
                    self.messages.put(value if isinstance(value, dict) else {"_invalid": True})
                except (ValueError, TypeError):
                    self.messages.put({"_invalid": True})
        finally:
            self.messages.put(None)

    def send(self, value):
        if time.monotonic() >= self.deadline:
            raise CodexManualError("codex_timeout")
        try:
            self.process.stdin.write(json.dumps(value, ensure_ascii=False, separators=(",", ":")) + "\n")
            self.process.stdin.flush()
        except (OSError, BrokenPipeError):
            raise CodexManualError("codex_connection_failed") from None

    def next_message(self):
        if self.deferred:
            return self.deferred.pop(0)
        return self._next_raw()

    def _next_raw(self):
        remaining = self.deadline - time.monotonic()
        if remaining <= 0:
            raise CodexManualError("codex_timeout")
        try:
            message = self.messages.get(timeout=remaining)
        except queue.Empty:
            raise CodexManualError("codex_timeout") from None
        if message is None:
            raise CodexManualError("codex_connection_closed")
        if message.get("_overflow"):
            raise CodexManualError("codex_response_too_large")
        if message.get("_invalid"):
            raise CodexManualError("codex_protocol_invalid")
        return message

    def rpc(self, method, params=None):
        request_id = self._next_id
        self._next_id += 1
        request = {"id": request_id, "method": method}
        if params is not None:
            request["params"] = params
        self.send(request)
        while True:
            message = self._next_raw()
            if message.get("id") == request_id and "method" not in message:
                if "error" in message:
                    raise CodexManualError("codex_request_failed")
                if "result" not in message:
                    raise CodexManualError("codex_protocol_invalid")
                return message["result"]
            # App Server can issue server-to-client requests. This client grants
            # nothing; deny with a fixed response and continue only for reads.
            if "id" in message and "method" in message:
                self.send({"id": message["id"], "error": {"code": -32601, "message": "Read-only client"}})
            elif "method" in message:
                self.deferred.append(message)

    def send_notification(self, method):
        self.send({"method": method})


class CodexManual:
    """Runs catalog reads and a single ephemeral turn in an owned child process."""

    def __init__(self, executable_resolver=None, popen=None):
        self._executable = executable_resolver or executable
        self._popen = popen or subprocess.Popen

    def _open(self, cwd, deadline):
        command = [self._executable(), "app-server", "--listen", "stdio://"]
        try:
            process = self._popen(
                command, cwd=str(cwd), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL, text=True, encoding="utf-8", bufsize=1,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
        except (OSError, ValueError):
            raise CodexManualError("codex_unavailable") from None
        session = _Session(process, deadline)
        try:
            session.rpc("initialize", {
                "clientInfo": {"name": "petcrew_accounts", "title": "PetCrew Accounts", "version": "1.0"},
                "capabilities": {"experimentalApi": True},
            })
            session.send_notification("initialized")
            return session
        except Exception:
            self._close(session)
            raise

    @staticmethod
    def _close(session):
        if session is None or session.closed:
            return
        process = session.process
        try:
            if process.poll() is None:
                process.terminate()
            try:
                process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                process.kill()
                try:
                    process.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    pass
        finally:
            session.closed = True

    @contextmanager
    def _temporary_session(self, prefix, deadline):
        with tempfile.TemporaryDirectory(prefix=prefix) as cwd:
            session = self._open(cwd, deadline)
            try:
                yield session, cwd
            finally:
                # Reap the owned child before Windows removes its working directory.
                self._close(session)

    def _read_models(self, session):
        result = session.rpc("model/list", {"includeHidden": False, "limit": 256})
        rows = result.get("data") if isinstance(result, dict) else None
        if not isinstance(rows, list) or len(rows) > 256:
            raise CodexManualError("codex_model_catalog_invalid")
        models = []
        seen = set()
        for row in rows:
            if not isinstance(row, dict):
                continue
            model_id, label = row.get("model"), row.get("displayName")
            if (isinstance(model_id, str) and 0 < len(model_id) <= 160 and model_id not in seen
                    and isinstance(label, str) and 0 < len(label) <= 200 and not row.get("hidden", False)):
                models.append({"id": model_id, "label": label})
                seen.add(model_id)
        return models

    @staticmethod
    def _read_identity(session, expected_row_id):
        account = session.rpc("account/read", {"refreshToken": False})
        quota = session.rpc("account/rateLimits/read")
        return _account_identity(account, quota, expected_row_id)

    def model_options(self, expected_identity, expected_row_id):
        deadline = time.monotonic() + 15
        session = None
        try:
            with self._temporary_session("petcrew-codex-catalog-", deadline) as (session, cwd):
                before_account_response = session.rpc("account/read", {"refreshToken": False})
                before_metadata = _account_metadata(before_account_response)
                quota = session.rpc("account/rateLimits/read")
                before = _account_identity(before_account_response, quota, expected_row_id)
                if before[0] != expected_identity:
                    raise CodexManualError("account_identity_changed")
                models = self._read_models(session)
                after_response = session.rpc("account/read", {"refreshToken": False})
                after_metadata = _account_metadata(after_response)
                if after_metadata != before_metadata or after_metadata["email"] != expected_identity:
                    raise CodexManualError("account_identity_changed")
                return models
        except CodexManualError:
            raise
        except (OSError, ValueError, TypeError, KeyError):
            raise CodexManualError("codex_request_failed") from None
        finally:
            self._close(session)

    def greet(self, expected_identity, expected_row_id, model):
        if not isinstance(model, str) or not model or len(model) > 160:
            raise CodexManualError("model_not_allowed")
        deadline = time.monotonic() + MAX_SECONDS
        session = None
        try:
            with self._temporary_session("petcrew-codex-greet-", deadline) as (session, cwd):
                before = self._read_identity(session, expected_row_id)
                if before[0] != expected_identity:
                    raise CodexManualError("account_identity_changed")
                models = self._read_models(session)
                if model not in {entry["id"] for entry in models}:
                    raise CodexManualError("model_not_allowed")
                started = session.rpc("thread/start", {
                    "approvalPolicy": "never", "sandbox": "read-only", "environments": [],
                    "ephemeral": True, "allowProviderModelFallback": False,
                    "model": model, "cwd": str(cwd),
                })
                thread = started.get("thread") if isinstance(started, dict) else None
                thread_id = thread.get("id") if isinstance(thread, dict) else None
                if not isinstance(thread_id, str) or not thread_id:
                    raise CodexManualError("codex_protocol_invalid")
                turn_result = session.rpc("turn/start", {
                    "threadId": thread_id, "model": model, "approvalPolicy": "never",
                    "sandboxPolicy": {"type": "readOnly", "networkAccess": False},
                    "environments": [], "cwd": str(cwd),
                    "input": [{"type": "text", "text": GREETING}],
                })
                turn = turn_result.get("turn") if isinstance(turn_result, dict) else None
                turn_id = turn.get("id") if isinstance(turn, dict) else None
                if not isinstance(turn_id, str) or not turn_id:
                    raise CodexManualError("codex_protocol_invalid")
                assistant = []
                while True:
                    message = session.next_message()
                    method = message.get("method")
                    params = message.get("params") or {}
                    if method == "item/started":
                        item = params.get("item") if isinstance(params, dict) else None
                        if params.get("threadId") not in (None, thread_id) or params.get("turnId") not in (None, turn_id):
                            continue
                        if isinstance(item, dict) and item.get("type") in {
                            "commandExecution", "functionCallOutput", "fileChange", "mcpToolCall",
                            "dynamicToolCall", "collabAgentToolCall", "webSearch", "imageGeneration",
                            "subAgentActivity",
                        }:
                            self._interrupt(session, thread_id, turn_id)
                            raise CodexManualError("codex_tool_activity_blocked")
                    elif method == "item/completed":
                        if params.get("threadId") not in (None, thread_id) or params.get("turnId") not in (None, turn_id):
                            continue
                        item = params.get("item") if isinstance(params, dict) else None
                        text = _assistant_text(item)
                        if text:
                            assistant.append(text)
                    elif method == "turn/completed":
                        if params.get("threadId") not in (None, thread_id):
                            continue
                        completed = params.get("turn") if isinstance(params, dict) else None
                        if isinstance(completed, dict) and completed.get("status") != "completed":
                            raise CodexManualError("codex_turn_failed")
                        break
                    elif "id" in message and "method" in message:
                        session.send({"id": message["id"], "error": {"code": -32601, "message": "Read-only client"}})
                after = self._read_identity(session, expected_row_id)
                if after != before or after[0] != expected_identity:
                    raise CodexManualError("account_identity_changed")
                answer = "\n".join(assistant).strip()
                if not answer or len(answer) > 16_384:
                    raise CodexManualError("codex_response_invalid")
                return answer
        except CodexManualError:
            raise
        except subprocess.TimeoutExpired:
            raise CodexManualError("codex_timeout") from None
        except (OSError, ValueError, TypeError, KeyError):
            raise CodexManualError("codex_request_failed") from None
        finally:
            self._close(session)

    @staticmethod
    def _interrupt(session, thread_id, turn_id):
        try:
            session.rpc("turn/interrupt", {"threadId": thread_id, "turnId": turn_id})
        except CodexManualError:
            pass
