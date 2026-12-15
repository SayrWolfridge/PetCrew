from datetime import datetime, timedelta, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import opencode_quota_fallback as fallback


class QuotaFallbackTests(unittest.TestCase):
    def setUp(self):
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.state = temporary.name
        self.now = datetime.now(timezone.utc)
        self.receipt = "completion:" + "a" * 64
        self.record = {"provider": "opencode", "phase": "failed", "completion_id": self.receipt,
                       "completed_at": self.now.isoformat()}
        self.owner = {"binding_id": "generation", "opencode_session_id": "ses_worker_1", "workspace": "test"}
        self.error = {"type": "provider.free-limit", "status": 429}
        self.failure = {"id": "msg_failure", "type": "assistant", "model": fallback.OLD, "finish": "error",
                        "error": self.error, "content": []}
        self.head = [{"type": "idle", "outcome": "failed", "error": self.error, "id": "msg_idle"},
                     self.failure, {"type": "user", "id": "msg_original"}]
        self.active = {}
        self.pending = {}
        self.catalog = [{"providerID": fallback.NEW["providerID"], "modelID": fallback.NEW["id"],
                        "enabled": True, "status": "active"}]
        self.model = fallback.OLD
        self.posts = []
        self.timeout = False
        self.change_head_on_switch = False

    def request(self, method, route, body=None):
        path = route.split("?")[0]
        last = path.rsplit("/", 1)[1]
        if method == "POST":
            self.posts.append((path, body))
            if last == "model":
                self.model = body["model"]
                if self.change_head_on_switch:
                    self.head.insert(0, {"type": "user", "id": "msg_new"})
                return None
            if self.timeout:
                raise TimeoutError
            return {"data": {"id": body["id"]}}
        values = {"model": self.catalog, "message": self.head, "active": self.active,
                  "ses_worker_1": {"id": "ses_worker_1", "model": self.model}}
        return {"data": values.get(last, self.pending.get(last, []))}

    def run_policy(self):
        return fallback.recover(self.record, binding=lambda: self.owner, current=lambda *_: True,
            now=self.now, request=self.request, completion_id=lambda *_: self.receipt,
            state_dir=self.state)

    def test_admission_and_replay(self):
        self.assertTrue(self.run_policy())
        self.assertTrue(self.run_policy())
        self.assertEqual(len(self.posts), 2)
        self.assertEqual(self.posts[0][1], {"model": fallback.NEW})
        self.assertEqual(self.posts[1][1]["text"], fallback.CONTINUE)
        self.assertEqual(self.posts[1][1]["delivery"], "queue")

    def test_timeout_after_admission_never_resends(self):
        self.timeout = True
        with self.assertRaises(TimeoutError):
            self.run_policy()
        self.assertFalse(self.run_policy())
        self.assertEqual(len(self.posts), 2)

    def test_original_has_output_or_tool_work(self):
        for content in ([{"type": "tool"}], [{"type": "text", "text": "partial"}]):
            self.failure["content"] = content
            self.assertFalse(self.run_policy())
        self.assertEqual(self.posts, [])

    def test_generic_429_and_go_quota_do_not_switch(self):
        for kind in ("provider.rate-limit", "provider.go-limit", "provider.unreachable"):
            self.error["type"] = kind
            self.assertFalse(self.run_policy())
        self.assertEqual(self.posts, [])

    def test_busy_and_pending_user_permission_or_form(self):
        self.active = {"ses_worker_1": {"type": "running"}}
        self.assertFalse(self.run_policy())
        self.active.clear()
        for route, item in (("inbox", {"type": "user"}), ("inbox", {"type": "synthetic"}),
                            ("request", {"sessionID": "ses_worker_1"}),
                            ("form", {"sessionID": "ses_worker_1"})):
            self.pending[route] = [item]
            self.assertFalse(self.run_policy())
            self.pending.clear()
        self.assertFalse(self.posts)

    def test_missing_catalog_stale_receipt_or_missing_binding(self):
        self.catalog[0]["enabled"] = False
        self.assertFalse(self.run_policy())
        self.catalog[0]["enabled"] = True
        self.record["completed_at"] = (self.now - timedelta(minutes=15)).isoformat()
        self.assertFalse(self.run_policy())
        self.owner = None
        self.assertFalse(self.run_policy())
        self.assertFalse(self.posts)

    def test_new_owner_input_observed_before_admission(self):
        self.change_head_on_switch = True
        self.assertFalse(self.run_policy())
        self.assertEqual(len(self.posts), 1)
        self.assertTrue(self.posts[0][0].endswith("/model"))


class PublicRouteTests(unittest.TestCase):
    def test_changing_provider_requires_local_opt_in(self):
        from unittest.mock import patch
        import os
        import opencode_relay
        record = {"provider": "opencode", "phase": "failed"}
        with patch.dict(os.environ, {}, clear=True), patch.object(
            opencode_relay, "_try_quota_fallback", return_value=True
        ) as recover, patch("return_journal.production_dispatcher") as dispatch:
            opencode_relay.process_completion_record(record)
            recover.assert_not_called()
            dispatch.return_value.process_event.assert_called_once_with(record)
            os.environ["PETCREW_ALLOW_GO_FALLBACK"] = "1"
            self.assertEqual(opencode_relay.process_completion_record(record), "quota_fallback_admitted")
            recover.assert_called_once_with(record)
