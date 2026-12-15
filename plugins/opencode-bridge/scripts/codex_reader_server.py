from __future__ import annotations

import base64
import hmac
import json
import re
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable

from codex_app_reader import capture_thread_anchor, read_thread_delta
from codex_relay import THREAD_ID_PATTERN
from codex_pickup import CodexPickup
from mika_source_intake import MikaSourceIntake
from event_connector import MAX_EVENT_BYTES, Rejected


SERVER_HOST = "127.0.0.1"
SERVER_PORT = 4099
MAX_REQUEST_BYTES = 1024 * 1024
PETCREW_MAX_REQUEST_BYTES = 64 * 1024
PETCREW_READ_DEADLINE_SECONDS = 2.0
MIKA_MAX_REQUEST_BYTES = 16 * 1024
MIKA_READ_DEADLINE_SECONDS = 2.0
REJECTED_BODY_DRAIN_BYTES = MAX_REQUEST_BYTES + 64 * 1024
REJECTED_BODY_DRAIN_DEADLINE_SECONDS = 1.0
REJECTED_BODY_DRAIN_CHUNK_BYTES = 16 * 1024


class CodexReaderServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(
        self,
        address: tuple[str, int],
        password: str,
        mcp_handler: Callable[[Any], dict[str, Any] | None] | None = None,
        *,
        petcrew_mcp_handler: Callable[[Any], dict[str, Any] | None] | None = None,
        mika_intake: MikaSourceIntake | None = None,
        source_pickup: Any | None = None,
        opencode_pickup: Any | None = None,
        dispatcher: Any | None = None,
        statistics_intake: Any | None = None,
        event_intake: Any | None = None,
    ) -> None:
        if event_intake is not None and address[0] != SERVER_HOST:
            raise ValueError("event intake requires IPv4 loopback")
        super().__init__(address, CodexReaderHandler)
        token = base64.b64encode(f"opencode:{password}".encode("utf-8")).decode("ascii")
        self.expected_authorization = f"Basic {token}"
        self.pickup = CodexPickup(password, dispatcher=dispatcher)
        self.expected_mcp_authorization = f"Bearer {password}"
        self.opencode_health_probe: Callable[[], bool] = lambda: False
        self.mcp_handler = mcp_handler
        self.petcrew_mcp_handler = petcrew_mcp_handler
        self.mika_intake = mika_intake
        self.source_pickup = source_pickup
        self.opencode_pickup = opencode_pickup
        self.dispatcher = dispatcher
        self.statistics_intake = statistics_intake
        self.event_intake = event_intake
        self.cowork_pickup = None


class CodexReaderHandler(BaseHTTPRequestHandler):
    server: CodexReaderServer
    protocol_version = "HTTP/1.1"

    def log_message(self, _format: str, *_args: Any) -> None:
        return

    def _authorized(self) -> bool:
        supplied = self.headers.get("Authorization", "")
        return hmac.compare_digest(supplied, self.server.expected_authorization)

    def _mcp_authorized(self) -> bool:
        supplied = self.headers.get("Authorization", "")
        return hmac.compare_digest(supplied, self.server.expected_mcp_authorization)

    def _send_json(self, status: int, payload: dict[str, Any]) -> None:
        encoded = json.dumps(
            payload,
            ensure_ascii=False,
            separators=(",", ":"),
        ).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(encoded)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(encoded)

    def _send_body_rejection(
        self,
        status: int,
        payload: dict[str, Any],
        *,
        max_drain_bytes: int = REJECTED_BODY_DRAIN_BYTES,
        drain_deadline_seconds: float = REJECTED_BODY_DRAIN_DEADLINE_SECONDS,
    ) -> None:
        drain_length = getattr(self, "_rejected_body_drain_length", None)
        if drain_length is None:
            self._send_json(status, payload)
            return
        self.close_connection = True
        self.send_response(status)
        encoded = json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(encoded)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(encoded)
        self.wfile.flush()
        self._drain_rejected_body(
            drain_length,
            max_drain_bytes=max_drain_bytes,
            deadline_seconds=drain_deadline_seconds,
        )

    def _drain_rejected_body(
        self,
        length: int,
        *,
        max_drain_bytes: int,
        deadline_seconds: float,
    ) -> None:
        remaining = min(length, max_drain_bytes)
        deadline = time.monotonic() + deadline_seconds
        previous_timeout = self.connection.gettimeout()
        try:
            while remaining > 0:
                time_left = deadline - time.monotonic()
                if time_left <= 0:
                    break
                self.connection.settimeout(time_left)
                chunk_size = min(remaining, REJECTED_BODY_DRAIN_CHUNK_BYTES)
                try:
                    chunk = self.rfile.read1(chunk_size)
                except (OSError, TimeoutError):
                    break
                if not chunk:
                    break
                remaining -= len(chunk)
        finally:
            try:
                self.connection.settimeout(previous_timeout)
            except OSError:
                pass

    def _require_authorization(self) -> bool:
        if self._authorized():
            return True
        self._send_json(401, {"error": "unauthorized"})
        return False

    def _require_mcp_authorization(self) -> bool:
        if self._mcp_authorized():
            return True
        self._send_json(401, {"error": "unauthorized"})
        return False

    def _reject_post(
        self,
        status: int,
        payload: dict[str, Any],
        *,
        max_drain_bytes: int = REJECTED_BODY_DRAIN_BYTES,
        drain_deadline_seconds: float = REJECTED_BODY_DRAIN_DEADLINE_SECONDS,
    ) -> None:
        self._rejected_body_drain_length = 0
        content_lengths = self.headers.get_all("Content-Length", [])
        if len(content_lengths) == 1:
            raw_length = content_lengths[0]
            if raw_length.isascii() and raw_length.isdigit():
                try:
                    self._rejected_body_drain_length = int(raw_length)
                except ValueError:
                    pass
        self._send_body_rejection(
            status,
            payload,
            max_drain_bytes=max_drain_bytes,
            drain_deadline_seconds=drain_deadline_seconds,
        )

    def _read_body(self, *, reject_duplicates: bool = False) -> dict[str, Any]:
        self._rejected_body_drain_length = None
        raw_length = self.headers.get("Content-Length")
        try:
            length = int(raw_length or "0")
        except ValueError as error:
            self._rejected_body_drain_length = 0
            raise ValueError("invalid Content-Length") from error
        if length <= 0 or length > MAX_REQUEST_BYTES:
            self._rejected_body_drain_length = max(length, 0)
            raise ValueError("invalid request size")
        def unique_object(pairs):
            result = {}
            for key, value in pairs:
                if key in result:
                    raise ValueError("duplicate request field")
                result[key] = value
            return result

        try:
            raw = self.rfile.read(length).decode("utf-8")
            if reject_duplicates:
                payload = json.loads(raw, object_pairs_hook=unique_object)
            else:
                payload = json.loads(raw)
        except (UnicodeDecodeError, ValueError) as error:
            raise ValueError("invalid JSON request") from error
        if not isinstance(payload, dict):
            raise ValueError("request body must be an object")
        return payload

    @staticmethod
    def _thread_id(payload: dict[str, Any]) -> str:
        value = payload.get("thread_id")
        if not isinstance(value, str) or THREAD_ID_PATTERN.fullmatch(value) is None:
            raise ValueError("valid thread_id is required")
        return value.lower()

    def do_GET(self) -> None:
        if self.path == "/v1/statistics/status":
            if not self._mcp_authorized():
                self._send_json(401, {"error": "unauthorized"})
                return
            intake = self.server.statistics_intake
            if intake is None:
                self._send_json(200, {"enabled": False})
                return
            try:
                self._send_json(200, intake.status())
            except Exception:
                self._send_json(503, {"error": "statistics_status_unavailable"})
            return
        if self.path == "/petcrew/mcp":
            if "Origin" in self.headers:
                self.close_connection = True
                self._send_json(403, {"error": "origin_forbidden"})
                return
            if self._require_mcp_authorization():
                self._send_json(405, {"error": "MCP SSE stream is not supported"})
            return
        if self.path == "/mcp":
            if self._require_mcp_authorization():
                self._send_json(405, {"error": "MCP SSE stream is not supported"})
            return
        if self.path == "/health":
            try:
                ready = self.server.opencode_health_probe() is True
            except Exception:
                ready = False
            self._send_json(200, {
                "healthy": ready, "relay_ready": True, "opencode_ready": ready,
                "service": "codex-return-reader", "protocol_version": 1,
                "pickup_protocol_version": 1,
            })
            return
        if self._require_authorization():
            self._send_json(404, {"error": "not found"})

    def do_POST(self) -> None:
        if self.path == "/v1/events":
            self._serve_events()
            return
        if self.path == "/v1/statistics/run-ack":
            self._serve_statistics_ack()
            return
        if self.path in {"/v1/statistics/result/read", "/v1/statistics/result/accept",
                         "/v1/statistics/result/problem-report"}:
            self._serve_statistics_result()
            return
        if self.path == "/v1/mika/card-event":
            self._serve_mika()
            return
        if self.path == "/mcp":
            self._serve_mcp()
            return
        if self.path == "/petcrew/mcp":
            self._serve_petcrew_mcp()
            return
        if not self._authorized():
            self._reject_post(401, {"error": "unauthorized"})
            return
        try:
            payload = self._read_body(reject_duplicates=self.path in {
                "/v1/relay/returns/list", "/v1/relay/notice/consume",
                "/v1/relay/notice/manual", "/v1/relay/notice/resolve",
                "/v1/relay/opencode/read", "/v1/relay/opencode/accept",
                "/v1/relay/cowork/read", "/v1/relay/cowork/accept",
                "/v1/relay/archive/prepare", "/v1/relay/archive/commit", "/v1/relay/archive/list",
            })
            if self.path in {"/v1/relay/cowork/read", "/v1/relay/cowork/accept"}:
                accept = self.path.endswith("/accept")
                fields = {"source_thread_id", "session_id", "completion_id"}
                if accept:
                    fields.add("acceptance_token")
                if set(payload) != fields:
                    raise ValueError("invalid Cowork pickup request fields")
                pickup = self.server.cowork_pickup
                if pickup is None:
                    self._send_json(503, {"error": "cowork_pickup_unavailable"})
                    return
                result = pickup.accept_return(**payload) if accept else pickup.read_return(**payload)
                self._send_json(200, {"result": result})
                return
            source_routes = {
                "/v1/relay/returns/list": ("relay_list_returns", {"source_thread_id"}),
                "/v1/relay/archive/prepare": ("relay_prepare_archive", {"source_thread_id", "items", "evidence_sha256"}),
                "/v1/relay/archive/commit": ("relay_archive_returns", {"source_thread_id", "items", "evidence_sha256", "archive_token"}),
                "/v1/relay/archive/list": ("relay_list_archived", {"source_thread_id"}),
                "/v1/relay/notice/consume": (
                    "relay_consume_notice", {"source_thread_id", "notice_id"}
                ),
                "/v1/relay/notice/manual": (
                    "relay_open_manual_pickup", {"source_thread_id"}
                ),
                "/v1/relay/notice/resolve": (
                    "relay_resolve_notice",
                    {"source_thread_id", "notice_id", "resolution_token"},
                ),
            }
            if self.path in source_routes:
                if set(payload) != source_routes[self.path][1]:
                    raise ValueError("invalid source pickup request fields")
                source_id = payload.get("source_thread_id")
                try:
                    parsed_source = uuid.UUID(source_id) if isinstance(source_id, str) else None
                except (TypeError, ValueError, AttributeError):
                    parsed_source = None
                if parsed_source is None or str(parsed_source) != source_id:
                    raise ValueError("source_thread_id must be a canonical UUID")
                if self.server.source_pickup is None:
                    self._send_json(503, {"error": "source_pickup_unavailable"})
                    return
                if "notice_id" in payload:
                    notice_id = payload["notice_id"]
                    if (
                        not isinstance(notice_id, str)
                        or not notice_id
                        or len(notice_id) > 200
                        or any(ord(char) < 32 or ord(char) == 127 for char in notice_id)
                    ):
                        raise ValueError("notice_id must be a bounded token")
                if "resolution_token" in payload:
                    token = payload["resolution_token"]
                    if (
                        not isinstance(token, str)
                        or len(token) != 64
                        or any(char not in "0123456789abcdef" for char in token)
                    ):
                        raise ValueError("resolution_token must be 64 lowercase hexadecimal characters")
                method = source_routes[self.path][0]
                if method == "relay_list_returns":
                    result = self.server.source_pickup.list_returns(source_id)
                elif method == "relay_prepare_archive":
                    result = self.server.source_pickup.prepare_archive(source_id, payload["items"], payload["evidence_sha256"])
                elif method == "relay_archive_returns":
                    result = self.server.source_pickup.archive_returns(source_id, payload["items"], payload["evidence_sha256"], payload["archive_token"])
                elif method == "relay_list_archived":
                    result = self.server.source_pickup.list_archived(source_id)
                elif method == "relay_consume_notice":
                    result = self.server.source_pickup.consume_notice(source_id, payload["notice_id"])
                elif method == "relay_open_manual_pickup":
                    result = self.server.source_pickup.open_manual_pickup(source_id)
                else:
                    result = self.server.source_pickup.resolve_notice(
                        source_id, payload["notice_id"], payload["resolution_token"]
                    )
                self._send_json(200, {"result": result})
                return
            opencode_routes = {
                "/v1/relay/opencode/read": {
                    "source_thread_id", "workspace", "session_id", "completion_id"
                },
                "/v1/relay/opencode/accept": {
                    "source_thread_id", "workspace", "session_id", "completion_id",
                    "acceptance_token",
                },
            }
            if self.path in opencode_routes:
                if set(payload) != opencode_routes[self.path]:
                    raise ValueError("invalid OpenCode pickup request fields")
                source_id = payload.get("source_thread_id")
                try:
                    parsed_source = uuid.UUID(source_id) if isinstance(source_id, str) else None
                except (TypeError, ValueError, AttributeError):
                    parsed_source = None
                if parsed_source is None or str(parsed_source) != source_id:
                    raise ValueError("source_thread_id must be a canonical UUID")
                if self.server.opencode_pickup is None:
                    self._send_json(503, {"error": "opencode_pickup_unavailable"})
                    return
                if (not isinstance(payload.get("session_id"), str)
                        or not payload["session_id"].startswith("ses")
                        or len(payload["session_id"]) > 200):
                    raise ValueError("valid session_id is required")
                if (not isinstance(payload.get("completion_id"), str)
                        or not re.fullmatch(r"completion:[0-9a-f]{64}", payload["completion_id"])):
                    raise ValueError("valid completion_id is required")
                if "acceptance_token" in payload and (
                    not isinstance(payload["acceptance_token"], str)
                    or not re.fullmatch(r"[0-9a-f]{64}", payload["acceptance_token"])
                ):
                    raise ValueError("exact acceptance_token from the read is required")
                args = dict(source_thread_id=source_id, workspace=payload.get("workspace"),
                            session_id=payload["session_id"],
                            completion_id=payload["completion_id"])
                if self.path.endswith("/accept"):
                    result = self.server.opencode_pickup.accept_return(
                        **args, acceptance_token=payload["acceptance_token"]
                    )
                else:
                    result = self.server.opencode_pickup.read_return(**args)
                self._send_json(200, {"result": result})
                return
            thread_id = self._thread_id(payload)
            if self.path == "/v1/codex/anchor":
                result = capture_thread_anchor(thread_id)
            elif self.path == "/v1/codex/delta":
                anchor = payload.get("anchor")
                if not isinstance(anchor, dict):
                    raise ValueError("valid anchor is required")
                result = read_thread_delta(thread_id, anchor)
            elif self.path == "/v1/codex/returns/list":
                if thread_id != payload.get("source_thread_id"):
                    raise ValueError("source task identity mismatch")
                result = self.server.pickup.list_returns(payload.get("source_thread_id"),
                                                        payload.get("workspace"))
            elif self.path in {"/v1/codex/return/read", "/v1/codex/return/accept"}:
                if thread_id != payload.get("target_thread_id"):
                    raise ValueError("target task identity mismatch")
                arguments = dict(source_thread_id=payload.get("source_thread_id"),
                                 target_thread_id=thread_id, workspace=payload.get("workspace"),
                                 completion_id=payload.get("completion_id"))
                if self.path.endswith("/accept"):
                    result = self.server.pickup.accept_return(**arguments,
                        acceptance_token=payload.get("acceptance_token"))
                else:
                    result = self.server.pickup.read_return(**arguments)
            else:
                self._send_json(404, {"error": "not found"})
                return
        except ValueError as error:
            self._send_body_rejection(400, {"error": str(error)})
            return
        except RuntimeError as error:
            self._send_json(409, {"error": str(error)})
            return
        except Exception as error:
            self._send_json(500, {"error": type(error).__name__})
            return
        self._send_json(200, {"result": result})

    def _serve_events(self) -> None:
        # The source credential is independent of Reader's other endpoints.
        self.close_connection = True
        intake = self.server.event_intake
        if intake is None:
            self._reject_post(503, {"error": "event_intake_disabled"}, max_drain_bytes=0)
            return
        sources = self.headers.get_all("X-PetCrew-Source", [])
        authorization = self.headers.get_all("Authorization", [])
        if len(sources) != 1 or len(authorization) != 1 or not authorization[0].startswith("Bearer "):
            self._reject_post(401, {"error": "unauthorized_source"}, max_drain_bytes=0)
            return
        source, token = sources[0], authorization[0][7:]
        if not intake.authorized(source, token):
            self._reject_post(401, {"error": "unauthorized_source"}, max_drain_bytes=0)
            return
        content_lengths = self.headers.get_all("Content-Length", [])
        if (len(content_lengths) != 1 or len(content_lengths[0]) > 8
                or not content_lengths[0].isascii() or not content_lengths[0].isdigit()
                or self.headers.get("Transfer-Encoding") is not None
                or self.headers.get_content_type() != "application/json"):
            self._reject_post(400, {"error": "invalid_request"}, max_drain_bytes=0)
            return
        length = int(content_lengths[0])
        if not 0 < length <= MAX_EVENT_BYTES:
            self._reject_post(413, {"error": "event_too_large"}, max_drain_bytes=0)
            return
        deadline = time.monotonic() + 2.0
        raw = bytearray()
        try:
            while len(raw) < length:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError
                self.connection.settimeout(remaining)
                chunk = self.rfile.read1(length - len(raw))
                if not chunk:
                    raise ValueError
                raw.extend(chunk)
        except (OSError, ValueError):
            self._send_json(400, {"error": "invalid_request"})
            return
        try:
            receipt = intake.intake(source, token, bytes(raw))
        except Rejected as error:
            self._send_json(error.status, {"error": str(error)})
            return
        self._send_json(receipt.status, {"event_id": receipt.event_id, "state": receipt.state})

    def _serve_statistics_ack(self) -> None:
        # Reuse this Reader's loopback listener and per-install bearer secret.
        self.close_connection = True
        if not self._mcp_authorized():
            self._reject_post(401, {"error": "unauthorized"},
                              max_drain_bytes=8192, drain_deadline_seconds=2.0)
            return
        intake = self.server.statistics_intake
        if intake is None:
            self._reject_post(503, {"error": "statistics_intake_disabled"},
                              max_drain_bytes=16384, drain_deadline_seconds=2.0)
            return
        lengths = self.headers.get_all("Content-Length", [])
        if (self.headers.get("Transfer-Encoding") is not None or len(lengths) != 1
                  or len(lengths[0]) > 8
                  or not lengths[0].isascii() or not lengths[0].isdigit()
                or self.headers.get_content_type() != "application/json"):
            self._reject_post(400, {"error": "invalid_request"},
                              max_drain_bytes=16384, drain_deadline_seconds=2.0)
            return
        length = int(lengths[0])
        if not 0 < length <= 8192:
            self._reject_post(413, {"error": "request_too_large"},
                              max_drain_bytes=16384, drain_deadline_seconds=2.0)
            return
        previous_timeout = self.connection.gettimeout()
        deadline = time.monotonic() + 2.0
        try:
            raw = bytearray()
            while len(raw) < length:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError
                self.connection.settimeout(remaining)
                chunk = self.rfile.read1(min(4096, length - len(raw)))
                if not chunk:
                    raise ValueError
                raw.extend(chunk)

            def unique(pairs):
                value = {}
                for key, item in pairs:
                    if key in value:
                        raise ValueError
                    value[key] = item
                return value

            payload = json.loads(raw.decode("utf-8"), object_pairs_hook=unique)
            if not isinstance(payload, dict):
                raise ValueError
        except (OSError, UnicodeError, ValueError):
            self._send_json(400, {"error": "invalid_request"})
            return
        finally:
              try:
                  self.connection.settimeout(previous_timeout)
              except OSError:
                  pass
        try:
            result = intake.acknowledge(payload)
        except Exception:
            self._send_json(409, {"error": "statistics_ack_unavailable"})
            return
        self._send_json(200, {"result": result})

    def _serve_statistics_result(self) -> None:
        self.close_connection = True
        if not self._mcp_authorized():
            self._reject_post(401, {"error": "unauthorized"}, max_drain_bytes=8192,
                              drain_deadline_seconds=2.0)
            return
        runtime = self.server.statistics_intake
        if runtime is None:
            self._reject_post(503, {"error": "statistics_intake_disabled"}, max_drain_bytes=8192,
                              drain_deadline_seconds=2.0)
            return
        lengths = self.headers.get_all("Content-Length", [])
        if (self.headers.get("Transfer-Encoding") is not None or len(lengths) != 1
                or len(lengths[0]) > 8 or not lengths[0].isascii() or not lengths[0].isdigit()
                or self.headers.get_content_type() != "application/json"):
            self._reject_post(400, {"error": "invalid_request"}, max_drain_bytes=8192,
                              drain_deadline_seconds=2.0)
            return
        length = int(lengths[0])
        if not 0 < length <= 8192:
            self._reject_post(413, {"error": "request_too_large"}, max_drain_bytes=8192,
                              drain_deadline_seconds=2.0)
            return
        previous_timeout = self.connection.gettimeout()
        deadline = time.monotonic() + 2.0
        try:
            raw = bytearray()
            while len(raw) < length:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError
                self.connection.settimeout(remaining)
                chunk = self.rfile.read1(min(4096, length - len(raw)))
                if not chunk:
                    raise ValueError("incomplete request")
                raw.extend(chunk)

            def unique(pairs):
                value = {}
                for key, item in pairs:
                    if key in value:
                        raise ValueError("duplicate request field")
                    value[key] = item
                return value

            payload = json.loads(raw.decode("utf-8"), object_pairs_hook=unique)
            if not isinstance(payload, dict):
                raise ValueError("invalid request")
            if self.path.endswith("/read"):
                if set(payload) != {"event_key", "source_thread_id"}:
                    raise ValueError("invalid result read fields")
                result = runtime.read_result(payload["event_key"], payload["source_thread_id"])
            elif self.path.endswith("/accept"):
                if set(payload) != {"event_key", "source_thread_id", "acceptance_token"}:
                    raise ValueError("invalid result acceptance fields")
                result = runtime.accept_result(payload["event_key"], payload["source_thread_id"],
                                               payload["acceptance_token"])
            else:
                problem_keys = {"event_key", "target_thread_id", "stage", "code"}
                if set(payload) not in (problem_keys, problem_keys | {"detail"}):
                    raise ValueError("invalid result problem fields")
                if ("detail" in payload and (not isinstance(payload["detail"], str)
                        or len(payload["detail"]) > 2000)):
                    raise ValueError("invalid result problem detail")
                result = runtime.report_problem(payload["event_key"], payload["target_thread_id"],
                                                payload["stage"], payload["code"], payload.get("detail"))
        except (OSError, UnicodeError, ValueError, TypeError):
            self._send_json(400, {"error": "invalid_request"})
            return
        except Exception:
            self._send_json(409, {"error": "statistics_result_unavailable"})
            return
        finally:
            try:
                self.connection.settimeout(previous_timeout)
            except OSError:
                pass
        self._send_json(200, {"result": result})

    def _serve_mika(self) -> None:
        # Close this route's connection even on early rejection of an unread body.
        self.close_connection = True
        try:
            if not self._mcp_authorized():
                self._reject_post(
                    401,
                    {"error": "unauthorized"},
                    max_drain_bytes=MIKA_MAX_REQUEST_BYTES,
                    drain_deadline_seconds=MIKA_READ_DEADLINE_SECONDS,
                )
                return
        except TypeError:
            self._reject_post(
                401,
                {"error": "unauthorized"},
                max_drain_bytes=MIKA_MAX_REQUEST_BYTES,
                drain_deadline_seconds=MIKA_READ_DEADLINE_SECONDS,
            )
            return
        intake = self.server.mika_intake
        if intake is None or not intake.enabled:
            self._send_json(503, {"error": "intake_disabled"})
            return
        lengths = self.headers.get_all("Content-Length", [])
        if self.headers.get("Transfer-Encoding") is not None or len(lengths) != 1:
            self._send_json(400, {"error": "invalid_request"})
            return
        try:
            if not lengths[0].isascii() or not lengths[0].isdigit():
                raise ValueError
            length = int(lengths[0])
            if length <= 0:
                raise ValueError
        except ValueError:
            self._send_json(400, {"error": "invalid_request"})
            return
        if length > MIKA_MAX_REQUEST_BYTES:
            self._send_json(413, {"error": "request_too_large"})
            return
        previous_timeout = self.connection.gettimeout()
        deadline = time.monotonic() + MIKA_READ_DEADLINE_SECONDS
        raw = bytearray()
        try:
            while len(raw) < length:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError
                self.connection.settimeout(remaining)
                chunk = self.rfile.read1(min(4096, length - len(raw)))
                if not chunk:
                    raise ValueError
                raw.extend(chunk)
            def unique_object(pairs):
                result = {}
                for key, value in pairs:
                    if key in result:
                        raise ValueError
                    result[key] = value
                return result
            payload = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_object)
            if not isinstance(payload, dict):
                raise ValueError
        except TimeoutError:
            self._send_json(408, {"error": "read_deadline"})
            return
        except (ValueError, UnicodeDecodeError, OSError, RecursionError):
            self._send_json(400, {"error": "invalid_request"})
            return
        finally:
            self.connection.settimeout(previous_timeout)
        receipt = intake.accept(payload)
        status = {"accepted": 202, "duplicate": 200, "unsupported": 202,
                  "rejected": 422, "stale": 422, "unavailable": 503}[receipt["status"]]
        try:
            self._send_json(status, {"result": receipt})
            self.wfile.flush()
        except OSError:
            return
        intake.after_response(receipt)

    def _serve_mcp(self) -> None:
        if not self._mcp_authorized():
            self._reject_post(401, {"error": "unauthorized"})
            return
        if self.server.mcp_handler is None:
            self._reject_post(503, {"error": "MCP handler is unavailable"})
            return
        try:
            message = self._read_body()
        except ValueError:
            self._send_body_rejection(
                400,
                {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Parse error"}},
            )
            return
        try:
            response = self.server.mcp_handler(message)
        except Exception:
            self._send_json(
                500,
                {"jsonrpc": "2.0", "id": message.get("id"),
                 "error": {"code": -32603, "message": "Internal error"}},
            )
            return
        if response is None:
            self.send_response(202)
            self.send_header("Content-Length", "0")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            return
        self._send_json(200, response)

    def _serve_petcrew_mcp(self) -> None:
        if not self._mcp_authorized():
            self._reject_post(401, {"error": "unauthorized"}, max_drain_bytes=0)
            return
        if "Origin" in self.headers:
            self._reject_post(403, {"error": "origin_forbidden"}, max_drain_bytes=0)
            return
        handler = self.server.petcrew_mcp_handler
        if handler is None:
            self._reject_post(503, {"error": "MCP handler is unavailable"}, max_drain_bytes=0)
            return
        self.close_connection = True
        previous_timeout = self.connection.gettimeout()
        deadline = time.monotonic() + PETCREW_READ_DEADLINE_SECONDS
        try:
            lengths = self.headers.get_all("Content-Length", [])
            if self.headers.get("Transfer-Encoding") is not None or len(lengths) != 1:
                raise ValueError("invalid request framing")
            raw_length = lengths[0]
            if not raw_length.isascii() or not raw_length.isdigit():
                raise ValueError("invalid Content-Length")
            length = int(raw_length)
            if length <= 0 or length > PETCREW_MAX_REQUEST_BYTES:
                raise ValueError("invalid request size")
            raw = bytearray()
            while len(raw) < length:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError
                self.connection.settimeout(remaining)
                chunk = self.rfile.read1(min(4096, length - len(raw)))
                if not chunk:
                    raise ValueError("incomplete request body")
                raw.extend(chunk)

            def unique_object(pairs):
                result = {}
                for key, value in pairs:
                    if key in result:
                        raise ValueError("duplicate request field")
                    result[key] = value
                return result

            message = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_object)
            if not isinstance(message, dict):
                raise ValueError("request body must be an object")
        except ValueError as error:
            status = 413 if "request size" in str(error) else 400
            self._send_body_rejection(
                status,
                {"jsonrpc": "2.0", "id": None,
                 "error": {"code": -32700, "message": "Parse error"}},
            )
            return
        except TimeoutError:
            self._send_json(408, {"error": "read_deadline"})
            return
        except (OSError, UnicodeDecodeError, RecursionError):
            self.close_connection = True
            self._send_body_rejection(
                400,
                {"jsonrpc": "2.0", "id": None,
                 "error": {"code": -32700, "message": "Parse error"}},
            )
            return
        finally:
            try:
                self.connection.settimeout(previous_timeout)
            except OSError:
                pass
        try:
            response = handler(message)
        except Exception:
            self._send_json(
                500,
                {"jsonrpc": "2.0", "id": message.get("id"),
                 "error": {"code": -32603, "message": "Internal error"}},
            )
            return
        if response is None:
            self.send_response(202)
            self.send_header("Content-Length", "0")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            return
        self._send_json(200, response)


def create_codex_reader_server(
    password: str,
    mcp_handler: Callable[[Any], dict[str, Any] | None] | None = None,
    *,
    petcrew_mcp_handler: Callable[[Any], dict[str, Any] | None] | None = None,
    host: str = SERVER_HOST,
    port: int = SERVER_PORT,
    mika_intake: MikaSourceIntake | None = None,
    source_pickup: Any | None = None,
    opencode_pickup: Any | None = None,
    dispatcher: Any | None = None,
    statistics_intake: Any | None = None,
    event_intake: Any | None = None,
) -> CodexReaderServer:
    if not isinstance(password, str) or not password:
        raise ValueError("reader password is required")
    return CodexReaderServer(
        (host, port), password, mcp_handler, petcrew_mcp_handler=petcrew_mcp_handler,
        mika_intake=mika_intake, source_pickup=source_pickup,
        opencode_pickup=opencode_pickup, dispatcher=dispatcher,
        statistics_intake=statistics_intake, event_intake=event_intake,
    )
