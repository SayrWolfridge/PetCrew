from __future__ import annotations

import hashlib
import json
import tempfile
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

import go_catalog
import native_worker
from native_worker import AccountWorker, WorkerError


def _row(account_id, source="opencode-go"):
    return {
        "id": account_id, "service": "OpenCode Go", "account": account_id, "label": "Go", "plan": "",
        "source": source, "observed_at": "2026-10-10T00:00:00Z", "error_code": None, "windows": [],
    }


class GoCatalogueTransportTests(unittest.TestCase):
    def test_fixed_authenticated_get_headers_and_bounds(self):
        received = {}

        class Response:
            def __enter__(self): return self
            def __exit__(self, *_args): return False
            def read1(self, size):
                received.setdefault("read_sizes", []).append(size)
                if len(received["read_sizes"]) == 1:
                    return b'{"data":[{"id":"glm-5.3"},{"id":"glm-5.3"},{"id":"qwen3-coder"}]}'
                return b""

        class Opener:
            def open(self, request, timeout):
                received["request"] = request
                received["timeout"] = timeout
                return Response()

        with mock.patch.object(go_catalog.urllib.request, "build_opener", return_value=Opener()) as build:
            models = go_catalog.fetch_catalogue("fixture-secret", "stable-session-id")
        self.assertEqual([item["id"] for item in models], ["glm-5.3", "qwen3-coder"])
        self.assertEqual(models[0]["label"], "glm 5.3")
        self.assertEqual(received["request"].full_url, go_catalog.ENDPOINT)
        headers = {key.lower(): value for key, value in received["request"].header_items()}
        self.assertEqual(headers["authorization"], "Bearer fixture-secret")
        self.assertEqual(headers["user-agent"], go_catalog.USER_AGENT)
        self.assertEqual(headers["x-opencode-session"], "stable-session-id")
        self.assertEqual(received["timeout"], go_catalog.TIMEOUT)
        self.assertLessEqual(max(received["read_sizes"]), 16 * 1024)
        self.assertIsInstance(build.call_args.args[0], go_catalog.NoRedirect)

    def test_redirect_and_malformed_or_oversized_catalogues_are_rejected(self):
        opener = mock.Mock()
        opener.open.side_effect = urllib.error.HTTPError(go_catalog.ENDPOINT, 302, "sensitive", {}, None)
        with mock.patch.object(go_catalog.urllib.request, "build_opener", return_value=opener):
            with self.assertRaises(go_catalog.GoCatalogError) as caught:
                go_catalog.fetch_catalogue("fixture-secret", "session")
        self.assertEqual(caught.exception.code, "opencode_go_catalog_redirect_refused")
        with self.assertRaises(go_catalog.GoCatalogError):
            go_catalog.validate_catalogue({"models": []})
        with self.assertRaises(go_catalog.GoCatalogError):
            go_catalog.validate_catalogue({"data": [{"id": "https://attacker.invalid"}]})
        with self.assertRaises(go_catalog.GoCatalogError):
            go_catalog.validate_catalogue({"data": [{"id": "safe"}] * (go_catalog.MODEL_LIMIT + 1)})

        class LargeResponse:
            def __enter__(self): return self
            def __exit__(self, *_args): return False
            def read1(self, size): return b"x" * min(size, go_catalog.RESPONSE_LIMIT + 1)

        with mock.patch.object(go_catalog.urllib.request, "build_opener", return_value=mock.Mock(open=lambda *_a, **_k: LargeResponse())):
            with self.assertRaises(go_catalog.GoCatalogError) as caught:
                go_catalog.fetch_catalogue("fixture-secret", "session")
        self.assertEqual(caught.exception.code, "opencode_go_catalog_too_large")

    def test_total_deadline_expires_while_reading_body(self):
        class SlowResponse:
            def __enter__(self): return self
            def __exit__(self, *_args): return False
            def read1(self, _size): return b"{"

        opener = mock.Mock(open=lambda *_args, **_kwargs: SlowResponse())
        with mock.patch.object(go_catalog.urllib.request, "build_opener", return_value=opener):
            with mock.patch.object(go_catalog.time, "monotonic", side_effect=[10.0, 10.0, 25.1]):
                with self.assertRaises(go_catalog.GoCatalogError) as caught:
                    go_catalog.fetch_catalogue("fixture-secret", "session")
        self.assertEqual(caught.exception.code, "opencode_go_catalog_timeout")


class GoCatalogueStateTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.key = "go-key-one"
        self.account_id = "go:" + hashlib.sha256(self.key.encode()).hexdigest()[:16]
        self.engine = mock.Mock()
        self.row = _row(self.account_id)
        self.engine.snapshot.return_value = {"accounts": [self.row], "refreshing_accounts": []}
        self.responses = [[{"id": "glm-5.3"}, {"id": "kimi-k2"}, {"id": "qwen3-coder"}, {"id": "deepseek-v4-flash"}, {"id": "mimo-v2.6-pro"}, {"id": "gpt-6-luna"}, {"id": "claude-haiku-5-5"}, {"id": "omen-alpha"}]]
        self.reads = []

        def reader(key, session):
            self.reads.append((key, session))
            value = self.responses.pop(0)
            if isinstance(value, Exception):
                raise value
            return value

        self.worker = AccountWorker(
            self.temp.name,
            engine=self.engine,
            auth_reader=lambda provider: self.key if provider == "opencode-go" else None,
            chat_sender=lambda *_args: "fixture answer",
            go_catalog_reader=reader,
        )

    def test_reload_removes_retired_models_and_failed_reload_retains_current_key_cache(self):
        initial = self.worker.model_options(self.account_id)
        self.worker.set_model(self.account_id, "mimo-v2.6-pro")
        self.responses.append([{"id": "glm-5.3"}, {"id": "kimi-k2"}])
        updated = self.worker.model_options(self.account_id)
        self.assertEqual({item["id"] for item in updated["models"]}, {"glm-5.3", "kimi-k2"})
        with self.assertRaises(WorkerError) as caught:
            self.worker.set_model(self.account_id, "mimo-v2.6-pro")
        self.assertEqual(caught.exception.code, "model_not_allowed")
        self.responses.append(go_catalog.GoCatalogError("opencode_go_catalog_request_failed"))
        with self.assertRaises(WorkerError) as caught:
            self.worker.model_options(self.account_id)
        self.assertEqual(caught.exception.code, "opencode_go_catalog_request_failed")
        self.assertEqual(self.worker._go_catalog_cache[self.account_id]["models"], updated["models"])
        self.worker.set_model(self.account_id, "kimi-k2")
        self.assertEqual(len(initial["models"]), 8)
        self.assertEqual(len(self.reads), 3)

    def test_key_identity_change_invalidates_cache(self):
        self.worker.model_options(self.account_id)
        self.key = "go-key-two"
        with self.assertRaises(WorkerError) as caught:
            self.worker.set_model(self.account_id, "glm-5.3")
        self.assertEqual(caught.exception.code, "opencode_go_account_credential_unavailable")
        self.assertNotIn(self.account_id, self.worker._go_catalog_cache)

    def test_mixed_go_model_selection_survives_worker_restart_until_explicit_validation(self):
        self.worker.model_options(self.account_id)
        self.worker.set_model(self.account_id, "qwen3-coder")
        selection_path = Path(self.temp.name) / "selected-models.json"

        def make_worker(catalogue):
            engine = mock.Mock()
            engine.snapshot.return_value = {"accounts": [self.row], "refreshing_accounts": []}
            sent = []
            worker = AccountWorker(
                self.temp.name,
                engine=engine,
                auth_reader=lambda provider: self.key if provider == "opencode-go" else None,
                chat_sender=lambda endpoint, headers, body: sent.append((endpoint, headers, json.loads(body))) or "fixture answer",
                go_catalog_reader=lambda *_args: catalogue,
            )
            return worker, sent

        restarted, sent = make_worker([{"id": "qwen3-coder"}, {"id": "glm-5.3"}])
        self.assertEqual(restarted.selected_models[self.account_id], "qwen3-coder")
        self.assertEqual(restarted._go_catalog_cache, {})
        self.assertEqual(selection_path.exists(), True)
        restarted.greet(self.account_id)
        self.assertEqual(sent[0][0], "https://opencode.ai/zen/go/v1/messages")
        self.assertEqual(sent[0][2]["model"], "qwen3-coder")

        restarted.set_model(self.account_id, "glm-5.3")
        restarted_again, _sent_again = make_worker([{"id": "qwen3-coder"}, {"id": "glm-5.3"}])
        self.assertEqual(restarted_again.selected_models[self.account_id], "glm-5.3")
        with self.assertRaises(WorkerError) as caught:
            restarted_again.set_model(self.account_id, "qwen-retired-model")
        self.assertEqual(caught.exception.code, "model_not_allowed")

    def test_account_removal_and_account_changed_row_invalidate_catalogue(self):
        self.worker.model_options(self.account_id)
        self.engine.snapshot.return_value = {"accounts": [], "refreshing_accounts": []}
        self.worker.snapshot()
        self.assertNotIn(self.account_id, self.worker._go_catalog_cache)

        self.engine.snapshot.return_value = {"accounts": [self.row], "refreshing_accounts": []}
        self.responses.append([{"id": "glm-5.3"}])
        self.worker.model_options(self.account_id)
        self.row["error_code"] = "account_changed"
        self.worker.snapshot()
        self.assertNotIn(self.account_id, self.worker._go_catalog_cache)

    def test_unknown_route_stops_before_post(self):
        self.worker.model_options(self.account_id)
        sent = []
        self.worker.chat_sender = lambda *args: sent.append(args) or "answer"
        # The exact provider ID is offered, while its transport family remains unverified.
        self.worker.set_model(self.account_id, "omen-alpha")
        with self.assertRaises(WorkerError) as caught:
            self.worker.greet(self.account_id)
        self.assertEqual(caught.exception.code, "provider_model_route_unverified")
        self.assertEqual(sent, [])


class GoManualRequestTests(unittest.TestCase):
    def _worker(self, models):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        key = "fixture-go-key"
        account_id = "go:" + hashlib.sha256(key.encode()).hexdigest()[:16]
        engine = mock.Mock()
        engine.snapshot.return_value = {"accounts": [_row(account_id)], "refreshing_accounts": []}
        sent = []

        def sender(endpoint, headers, body):
            sent.append((endpoint, dict(headers), json.loads(body)))
            return "reply"

        worker = AccountWorker(temp.name, engine=engine, auth_reader=lambda _provider: key, chat_sender=sender, go_catalog_reader=lambda *_args: [{"id": model} for model in models])
        worker.model_options(account_id)
        return worker, account_id, sent, engine

    def test_three_documented_api_schemas_and_stable_manual_post(self):
        cases = [
            ("gpt-6-luna", "/responses", "Bearer fixture-go-key", "responses"),
            ("claude-haiku-5-5", "/messages", None, "messages"),
            ("glm-5.3", "/chat/completions", "Bearer fixture-go-key", "chat"),
        ]
        for model, suffix, authorization, schema in cases:
            with self.subTest(model=model):
                worker, account_id, sent, engine = self._worker([model])
                worker.set_model(account_id, model)
                worker.greet(account_id)
                worker.greet(account_id)
                self.assertEqual(len(sent), 2)
                endpoint, headers, body = sent[0]
                self.assertEqual(endpoint, "https://opencode.ai/zen/go/v1" + suffix)
                self.assertEqual(headers["User-Agent"], "PetCrew-Accounts/0.1")
                self.assertEqual(headers["x-opencode-session"], sent[1][1]["x-opencode-session"])
                self.assertEqual(body["model"], model)
                if schema == "responses":
                    self.assertEqual(headers["Authorization"], authorization)
                    self.assertEqual({key: body[key] for key in ("input", "max_output_tokens", "stream", "store")}, {"input": "Как дела?", "max_output_tokens": 64, "stream": False, "store": False})
                elif schema == "messages":
                    self.assertNotIn("Authorization", headers)
                    self.assertEqual(headers["x-api-key"], "fixture-go-key")
                    self.assertEqual(headers["anthropic-version"], "2023-06-01")
                    self.assertEqual(body["messages"], [{"role": "user", "content": "Как дела?"}])
                    self.assertEqual(body["max_tokens"], 64)
                else:
                    self.assertEqual(headers["Authorization"], authorization)
                    self.assertEqual(body["messages"], [{"role": "user", "content": "Как дела?"}])
                    self.assertEqual(body["max_tokens"], 64)
                self.assertFalse(body["stream"])
                self.assertEqual(engine.refresh.call_count, 2)

    def test_text_parsing_only_returns_assistant_text_from_all_three_shapes(self):
        self.assertEqual(native_worker.AccountWorker._assistant_text({"choices": [{"message": {"content": "chat text"}, "finish_reason": "stop"}]}), ("chat text", False))
        self.assertEqual(native_worker.AccountWorker._assistant_text({"output": [{"type": "reasoning", "summary": [{"text": "secret reasoning"}]}, {"type": "function_call", "arguments": "do not run"}, {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "response text"}]}]}), ("response text", False))
        self.assertEqual(native_worker.AccountWorker._assistant_text({"content": [{"type": "thinking", "thinking": "secret reasoning"}, {"type": "tool_use", "name": "ignored"}, {"type": "text", "text": "message text"}]}), ("message text", False))


if __name__ == "__main__":
    unittest.main()
