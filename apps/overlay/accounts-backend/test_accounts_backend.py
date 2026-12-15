from __future__ import annotations

import hashlib
import io
import json
import subprocess
import tempfile
import threading
import time
import unittest
import uuid
import urllib.error
from pathlib import Path
from unittest import mock

import native_worker
from native_worker import AccountWorker, WorkerError, process_line, serve
from quota_engine import QuotaEngine


def quota_row(identity, source, *, error=None, remaining=42):
    return {
        "id": identity, "service": source, "account": identity, "label": source, "plan": "",
        "source": source, "observed_at": None if error else "2026-10-08T00:00:00Z", "error_code": error,
        "windows": [] if error else [{"label": "week", "remaining": remaining, "limit": 100}],
    }


class QuotaEngineTests(unittest.TestCase):
    def test_no_remote_collectors_in_public_defaults(self):
        with tempfile.TemporaryDirectory() as folder:
            engine = QuotaEngine(Path(folder) / "quota.json")
            self.assertEqual(set(engine.collectors), {"codex-local", "opencode-go", "xiaomi-console"})

    def test_row_refresh_is_source_scoped_and_source_sharing_is_visible(self):
        with tempfile.TemporaryDirectory() as folder:
            calls = {"one": 0, "two": 0}
            rows_one = [quota_row("one:a", "one"), quota_row("one:b", "one")]
            rows_two = [quota_row("two:a", "two")]

            def first():
                calls["one"] += 1
                return rows_one

            def second():
                calls["two"] += 1
                return rows_two

            engine = QuotaEngine(Path(folder) / "quotas.json", {"one": first, "two": second}, min_refresh=0)
            engine.refresh()
            self.assertTrue(engine.done.wait(2))
            initial = engine.snapshot()
            self.assertEqual(initial["source_sharing"], {"one": ["one:a", "one:b"]})
            rows_one = [quota_row("one:a", "one", remaining=1), quota_row("one:b", "one", remaining=2)]
            engine.refresh("one:a")
            self.assertTrue(engine.done.wait(2))
            self.assertEqual(calls, {"one": 2, "two": 1})
            after = engine.snapshot()
            self.assertEqual(next(row for row in after["accounts"] if row["id"] == "one:a")["windows"][0]["remaining"], 1)
            self.assertEqual(next(row for row in after["accounts"] if row["id"] == "two:a")["windows"][0]["remaining"], 42)

    def test_unknown_id_rejected_and_inflight_and_cooldown_are_per_source(self):
        with tempfile.TemporaryDirectory() as folder:
            entered = threading.Event()
            release = threading.Event()
            calls = {"one": 0, "two": 0}

            def first():
                calls["one"] += 1
                entered.set()
                release.wait(2)
                return [quota_row("one:a", "one")]

            def second():
                calls["two"] += 1
                return [quota_row("two:a", "two")]

            engine = QuotaEngine(Path(folder) / "quotas.json", {"one": first, "two": second}, min_refresh=100)
            with self.assertRaises(KeyError):
                engine.refresh("missing")
            engine.refresh()
            self.assertTrue(entered.wait(1))
            engine.refresh_source("two")
            # Source one remains in-flight; source two has its own independent worker.
            engine.refresh_source("one")
            self.assertEqual(calls, {"one": 1, "two": 1})
            self.assertTrue(engine.snapshot()["refreshing"])
            release.set()
            self.assertTrue(engine.done.wait(2))
            deferred = engine.refresh("one:a")
            self.assertGreater(deferred["refresh_deferred_seconds"], 0)
            self.assertEqual(calls, {"one": 1, "two": 1})

    def test_failure_keeps_last_good_values_and_exact_prior_identity(self):
        with tempfile.TemporaryDirectory() as folder:
            engine = QuotaEngine(Path(folder) / "quotas.json", {"one": lambda: [quota_row("one:a", "one")]}, min_refresh=0)
            engine.refresh()
            self.assertTrue(engine.done.wait(2))
            engine.collectors = {"one": lambda: [quota_row("one:a", "one", error="provider_unavailable")]}
            engine.refresh()
            self.assertTrue(engine.done.wait(2))
            row = engine.snapshot()["accounts"][0]
            self.assertEqual((row["id"], row["error_code"], row["windows"][0]["remaining"]), ("one:a", "provider_unavailable", 42))


class AccountWorkerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.go_key = "fixture-" + uuid.uuid4().hex
        self.go_id = "go:" + hashlib.sha256(self.go_key.encode()).hexdigest()[:16]
        self.go_row = quota_row(self.go_id, "opencode-go")
        self.engine = mock.Mock()
        self.engine.path = Path(self.temp.name) / "quotas.json"
        self.engine.snapshot.return_value = {"schema_version": 1, "accounts": [self.go_row], "refreshing_accounts": [], "source_accounts": {"opencode-go": [self.go_id]}}
        self.worker = AccountWorker(
            self.temp.name,
            engine=self.engine,
            auth_reader=lambda provider: self.go_key if provider == "opencode-go" else None,
            chat_sender=lambda *_args: "fixture reply",
            cookie_saver=lambda _cookie: None,
            go_catalog_reader=lambda _key, _session: [
                {"id": "glm-5.3"}, {"id": "kimi-k2"}, {"id": "qwen3-coder"},
                {"id": "deepseek-v4-flash"}, {"id": "mimo-v2.6-pro"}, {"id": "gpt-6-luna"},
                {"id": "mimo-v2.6-flash"},
            ],
        )

    def test_model_options_are_identity_scoped_and_selection_starts_empty(self):
        result = self.worker.snapshot()
        self.assertEqual(result["selected_models"], {})
        self.assertIn(self.go_id, result["capabilities"])
        options = self.worker.model_options(self.go_id)
        offered = {model["id"] for model in options["models"]}
        self.assertGreaterEqual(len(offered), 5)
        self.assertTrue({"glm-5.3", "kimi-k2", "qwen3-coder", "deepseek-v4-flash"}.issubset(offered))
        self.assertEqual(len(offered), len(options["models"]))
        with self.assertRaises(WorkerError) as caught:
            self.worker.model_options("go:another-account")
        self.assertEqual(caught.exception.code, "unknown_account")

    def test_manual_greeting_makes_one_call_and_persists_only_model_choice(self):
        sent = []

        def sender(endpoint, headers, body):
            sent.append((endpoint, headers, json.loads(body)))
            return "transient fixture answer"

        self.worker.chat_sender = sender
        self.worker.model_options(self.go_id)
        with self.assertRaises(WorkerError) as caught:
            self.worker.greet(self.go_id)
        self.assertEqual(caught.exception.code, "model_not_selected")
        self.assertEqual(sent, [])
        self.worker.set_model(self.go_id, "mimo-v2.6-flash")
        result = self.worker.greet(self.go_id)
        self.assertEqual(len(sent), 1)
        endpoint, headers, body = sent[0]
        self.assertEqual(endpoint, native_worker.PROVIDERS["opencode-go"]["endpoint"])
        self.assertEqual(body["messages"], [{"role": "user", "content": "Как дела?"}])
        self.assertEqual(body["max_tokens"], 64)
        self.assertEqual(headers["User-Agent"], "PetCrew-Accounts/0.1")
        self.assertRegex(headers["x-opencode-session"], r"^[0-9a-f-]{36}$")
        self.assertEqual(result["response"], "transient fixture answer")
        self.engine.refresh.assert_called_once_with(self.go_id)
        saved = (Path(self.temp.name) / "selected-models.json").read_text(encoding="utf-8")
        self.assertIn("mimo-v2.6-flash", saved)
        self.assertNotIn(self.go_key, saved)
        self.assertNotIn("Как дела?", saved)
        self.assertNotIn("transient fixture answer", saved)
        self.assertNotIn("Bearer ", json.dumps(self.worker.snapshot()))

    def test_xiaomi_model_source_and_endpoint_are_unchanged(self):
        provider = native_worker.PROVIDERS["xiaomi-console"]
        self.assertEqual(provider["endpoint"], "https://token-plan-sgp.xiaomimimo.com/v1/chat/completions")
        self.assertEqual(provider["models"][0][0], "mimo-v2.6-pro")

    def test_chat_transport_posts_once_to_fixed_route_and_refuses_redirect(self):
        captured = {"calls": 0, "read_sizes": []}

        class Response:
            def __enter__(self): return self
            def __exit__(self, *_args): return False
            def read1(self, size):
                captured["read_sizes"].append(size)
                return b'{"choices":[{"message":{"content":"ok"}}]}' if len(captured["read_sizes"]) == 1 else b""

        class Opener:
            def open(self, request, timeout):
                captured["calls"] += 1
                captured["request"] = request
                captured["timeout"] = timeout
                return Response()

        with mock.patch.object(native_worker.urllib.request, "build_opener", return_value=Opener()) as build:
            answer = self.worker._send_chat("https://opencode.ai/zen/go/v1/chat/completions", {}, b"{}")
        self.assertEqual(answer, "ok")
        self.assertEqual(captured["calls"], 1)
        self.assertEqual(captured["timeout"], 20)
        self.assertLessEqual(max(captured["read_sizes"]), 16 * 1024)
        handler = build.call_args.args[0]
        self.assertIsInstance(handler, native_worker.NoRedirect)
        self.assertIsNone(handler.redirect_request(None, None, None))

        opener = mock.Mock()
        opener.open.side_effect = urllib.error.HTTPError("https://fixed.invalid/", 302, "secret", {}, None)
        with mock.patch.object(native_worker.urllib.request, "build_opener", return_value=opener):
            with self.assertRaises(WorkerError) as caught:
                self.worker._send_chat("https://opencode.ai/zen/go/v1/chat/completions", {}, b"{}")
        self.assertEqual(caught.exception.code, "provider_redirect_refused")
        opener.open.assert_called_once()

    def test_empty_truncated_completion_is_accepted(self):
        class Response:
            def __enter__(self): return self
            def __exit__(self, *_args): return False
            def read1(self, _size):
                if not hasattr(self, "read"):
                    self.read = True
                    return b'{"choices":[{"message":{"content":""},"finish_reason":"length"}]}'
                return b""

        class Opener:
            def open(self, _request, timeout):
                self.timeout = timeout
                return Response()

        with mock.patch.object(native_worker.urllib.request, "build_opener", return_value=Opener()):
            self.assertEqual(self.worker._send_chat("https://fixed.example/api", {}, b"{}"), "")

    def test_xiaomi_binding_requires_healthy_current_cookie_and_only_saves_fingerprint(self):
        cookie = "api-platform_serviceToken=" + uuid.uuid4().hex + "; userId=fixture-user"
        normalized = native_worker.xiaomi_probe.normalize_cookie(cookie)
        identity, _masked = native_worker.xiaomi_probe._identity(normalized)
        xiaomi_row = quota_row(identity, "xiaomi-console")
        self.engine.snapshot.return_value = {"accounts": [xiaomi_row], "refreshing_accounts": []}
        key = "fixture-" + uuid.uuid4().hex
        worker = AccountWorker(self.temp.name, engine=self.engine, auth_reader=lambda provider: key if provider == "xiaomi-token-plan-sgp" else None)
        with mock.patch.object(native_worker, "load_cookie", return_value=normalized):
            result = worker.bind_xiaomi_key(identity)
            self.assertEqual(result, {"account_id": identity, "bound": True})
            self.assertEqual(worker._matching_key(xiaomi_row), key)
            contents = worker.binding_path.read_text(encoding="utf-8")
            self.assertNotIn(key, contents)
            self.assertEqual(json.loads(contents)["binding"]["account_id"], identity)
            sent = []
            worker.chat_sender = lambda *args: (sent.append(args), "reply")[1]
            worker.set_model(identity, "mimo-v2.6-pro")
            self.assertEqual(worker.greet(identity)["response"], "reply")
            self.assertEqual(len(sent), 1)
            endpoint, headers, body = sent[0]
            self.assertEqual(endpoint, native_worker.PROVIDERS["xiaomi-console"]["endpoint"])
            self.assertEqual(headers["api-key"], key)
            self.assertEqual(json.loads(body)["max_completion_tokens"], 64)
            worker.auth_reader = lambda _provider: "rotated-key"
            self.assertIsNone(worker._matching_key(xiaomi_row))
            with self.assertRaises(WorkerError) as caught:
                worker.greet(identity)
            self.assertEqual(caught.exception.code, "xiaomi_account_binding_unverified")
            self.assertEqual(len(sent), 1)
            worker.auth_reader = lambda _provider: key
            with mock.patch.object(native_worker, "load_cookie", return_value="userId=other; api-platform_serviceToken=other"):
                self.assertIsNone(worker._matching_key(xiaomi_row))

    def test_connect_cookie_returns_boolean_and_requests_xiaomi_only(self):
        received = []
        self.worker.cookie_saver = received.append
        cookie = "api-platform_serviceToken=" + uuid.uuid4().hex + "; userId=fixture-user"
        reply = self.worker.connect_xiaomi(cookie)
        self.assertIs(reply, True)
        self.assertEqual(received, [cookie])
        self.engine.refresh_source.assert_called_once_with("xiaomi-console")
        encoded = json.dumps(reply)
        self.assertNotIn(cookie, encoded)

    def test_accounts_xiaomi_session_owns_its_cookie_identity(self):
        session_cookie = "api-platform_serviceToken=" + uuid.uuid4().hex + "; userId=session-user"
        other_cookie = "api-platform_serviceToken=" + uuid.uuid4().hex + "; userId=other"
        with mock.patch.dict("os.environ", {"MIMO_USAGE_COOKIE": other_cookie}):
            # The source must load the explicit private DPAPI session without consulting shared credentials.
            with mock.patch("xiaomi_session.load_cookie", return_value=session_cookie) as load:
                import xiaomi_probe
                self.assertEqual(xiaomi_probe.get_cookie(Path(self.temp.name) / "xiaomi-session.dpapi"), session_cookie)
                load.assert_called_once()

    def test_subscription_projection_uses_unique_exact_identity_and_synthesizes_unbound_openai(self):
        record = {
            "id": "sub-openai", "service": "OpenAI", "account": "owner@example", "users": [],
            "plan": "Plus", "status": "active", "event_kind": "renews", "event_date": "2026-11-01",
            "amount": 20.0, "currency": "USD", "billing_period": "month", "source_url": None,
            "observed_at": None, "source_kind": "manual", "notes": "", "manual_updated_at": None,
        }
        dataset = {"schema_version": 1, "subscriptions": [record]}
        self.assertTrue(AccountWorker._valid_subscription_dataset(dataset))
        exact = quota_row("remote:openai:owner@example", "remote-ssh")
        exact["service"] = "Сервер / Mac"
        exact["label"] = "OpenAI"
        exact["account"] = "owner@example"
        self.assertEqual(self.worker._project_subscriptions([record], [exact]), ([{**record, "account_id": exact["id"]}], []))
        projected, additions = self.worker._project_subscriptions([record], [self.go_row])
        self.assertEqual(projected[0]["account_id"], "subscription:sub-openai")
        self.assertEqual(additions[0]["error_code"], "quota_source_unbound")
        self.assertEqual(additions[0]["observed_at"], None)
        self.assertEqual(self.worker._capability(additions[0])["refresh"], False)
        _projected_without_go, additions_without_go = self.worker._project_subscriptions([record], [])
        self.assertEqual(additions_without_go[0]["id"], "subscription:sub-openai")
        duplicate, duplicate_rows = self.worker._project_subscriptions([record], [exact, {**exact, "id": "remote:openai:duplicate"}])
        self.assertEqual(duplicate[0]["account_id"], "subscription:sub-openai")
        self.assertEqual(len(duplicate_rows), 1)

    def test_unmatched_opencode_billing_row_stays_visible_as_subscription_identity(self):
        record = {
            "id": "go-billing", "service": "OpenCode Go", "account": "owner@example", "users": [],
            "plan": "Go", "status": "active", "event_kind": "renews", "event_date": "2026-11-02",
            "amount": None, "currency": None, "billing_period": "unknown", "source_url": None,
            "observed_at": None, "source_kind": "manual", "notes": "",
        }
        projected, additions = self.worker._project_subscriptions([record], [self.go_row])
        self.assertEqual(projected[0]["account_id"], "subscription:go-billing")
        self.assertEqual(additions[0]["id"], "subscription:go-billing")
        self.assertEqual(additions[0]["source"], "subscription-register")

    def test_normalized_seed_imports_only_absent_destinations_and_preserves_seed(self):
        record = {
            "id": "sub-seed", "service": "OpenAI", "account": "owner@example", "users": [],
            "plan": "Plus", "status": "active", "event_kind": "ends", "event_date": "2026-12-01",
            "amount": None, "currency": None, "billing_period": "unknown", "source_url": None,
            "observed_at": None, "source_kind": "manual", "notes": "seed", "manual_updated_at": None,
        }
        dataset = {"schema_version": 1, "subscriptions": [record]}
        quota = {"schema_version": 1, "refresh_seconds": 300, "attempted_at": None, "accounts": [self.go_row]}
        seed = {"schema_version": 1, "subscriptions": dataset, "quotas": quota}
        seed_path = Path(self.temp.name) / "accounts-import.json"
        seed_path.write_text(json.dumps(seed), encoding="utf-8")
        original_seed = seed_path.read_bytes()
        engine = QuotaEngine(Path(self.temp.name) / "private-quotas.json", collectors={})
        worker = AccountWorker(self.temp.name, engine=engine)
        worker._import_seed(seed_path)
        self.assertEqual(json.loads(worker.subscription_path.read_text(encoding="utf-8")), dataset)
        self.assertEqual(json.loads(engine.path.read_text(encoding="utf-8"))["accounts"], [self.go_row])
        self.assertEqual(seed_path.read_bytes(), original_seed)
        worker.subscription_path.write_text('{"schema_version":1,"subscriptions":[]}', encoding="utf-8")
        engine.path.write_text('{"schema_version":1,"accounts":[]}', encoding="utf-8")
        worker._import_seed(seed_path)
        self.assertEqual(json.loads(worker.subscription_path.read_text(encoding="utf-8"))["subscriptions"], [])
        self.assertEqual(json.loads(engine.path.read_text(encoding="utf-8"))["accounts"], [])

    def test_stdio_envelope_and_request_bounds(self):
        reply = process_line(json.dumps({"id": "r1", "action": "model_options", "account_id": self.go_id}).encode(), self.worker)
        self.assertEqual(reply["id"], "r1")
        self.assertTrue(reply["ok"])
        too_big = process_line(b" " * (native_worker.REQUEST_LIMIT + 1), self.worker)
        self.assertEqual(too_big["error"], "request_too_large")
        unknown = process_line(json.dumps({"id": "r2", "action": "snapshot", "cookie": "secret"}).encode(), self.worker)
        self.assertEqual(unknown["error"], "unknown_field")
        incoming = io.BytesIO(b'{"id":"r3","action":"snapshot"}\n')
        outgoing = io.BytesIO()
        serve(incoming, outgoing, self.worker)
        envelopes = [json.loads(line) for line in outgoing.getvalue().splitlines()]
        self.assertEqual(envelopes[0]["id"], "r3")
        self.assertTrue(envelopes[0]["ok"])


if __name__ == "__main__":
    unittest.main()
