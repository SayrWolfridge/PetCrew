import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import opencode_bridge as bridge


class SessionModelSelectionTests(unittest.TestCase):
    def setUp(self):
        folder = self.enterContext(tempfile.TemporaryDirectory())
        self.workspace = str(Path(folder).resolve())
        self.session = "ses_modeltest1"
        self.other_session = "ses_modeltest2"
        self.thread = "01a00000-0000-7000-8000-1f159f67708b"
        self.model = {"providerID": "example", "id": "first"}
        self.target = {"providerID": "example", "id": "second/release"}
        self.catalog = [{"providerID": "example", "modelID": "second/release",
                         "enabled": True, "status": "active"}]
        self.binding = {"workspace": self.workspace, "codex_thread_id": self.thread, "binding_id": "parent"}
        self.active = {}
        self.inbox = []
        self.forms = []
        self.permissions = []
        self.posts = []
        self.ignore_switch = False
        self.lose_reply = False
        self.argv = {"workspace": self.workspace, "codex_thread_id": self.thread,
                     "session_id": self.session, "model": "example/second/release"}
        self.enterContext(patch.object(bridge, "ensure_server", return_value={"api_major": 2}))
        self.enterContext(patch.object(bridge, "_raw_http_request", side_effect=self.exchange))
        self.read_binding = self.enterContext(patch.object(
            bridge, "read_session_binding", side_effect=lambda _: self.binding
        ))

    def exchange(self, method, path, *, body=None, workspace=None, **_):
        parts = urlsplit(path)
        route = "/api/session/" + self.session
        if parts.path in (route, route + "/prompt"):
            self.assertEqual(workspace, self.workspace)
        elif parts.path != "/api/session/active":
            self.assertEqual(parse_qs(parts.query)["location[directory]"], [self.workspace])
        if method == "GET":
            responses = {
                route: {"id": self.session, "location": {"directory": self.workspace}, "model": self.model},
                "/api/model": self.catalog,
                "/api/session/active": self.active,
                route + "/inbox": self.inbox,
                "/api/form": self.forms,
                "/api/permission/request": self.permissions,
            }
            return {"data": responses[parts.path]}
        self.posts.append((method, parts.path, body))
        if parts.path == route + "/model":
            if not self.ignore_switch:
                self.model = body["model"]
            if self.lose_reply:
                raise TimeoutError("lost response")
            return None
        self.assertEqual(parts.path, route + "/prompt")
        return {"data": {"id": "msg_single"}}

    def select(self):
        result = bridge.call_tool("opencode_set_session_model", self.argv)
        return json.loads(result["content"][0]["text"])

    def test_select_repeat_and_continue_once_in_same_session(self):
        self.active = {self.other_session: {"type": "running"}}
        self.forms = [{"sessionID": self.other_session}]
        self.assertEqual(self.select(), {
            "session_id": self.session, "previous_model": "example/first",
            "model": "example/second/release", "state": "selected",
        })
        self.assertEqual(self.select()["state"], "unchanged")
        continuation = {"workspace": self.workspace, "codex_thread_id": self.thread,
                        "session_id": self.session, "prompt": "Synthetic follow-up"}
        with patch.object(bridge, "register_binding", return_value=(self.binding, False, None)) as register:
            bridge.call_tool("opencode_continue", continuation)
        register.assert_called_once_with(self.session, self.workspace, self.thread, transfer_parent=False)
        self.assertEqual(self.posts, [
            ("POST", f"/api/session/{self.session}/model", {"model": self.target}),
            ("POST", f"/api/session/{self.session}/prompt", {"text": "Synthetic follow-up"}),
        ])
        self.assertEqual(self.binding["binding_id"], "parent")

    def test_invalid_model_ownership_catalog_and_open_work_fail_before_post(self):
        self.argv["session_id"] = "ses_bad/model"
        with self.assertRaisesRegex(ValueError, "valid OpenCode session"):
            self.select()
        self.argv["session_id"] = self.session
        self.argv["model"] = "missing"
        with self.assertRaisesRegex(ValueError, "provider/model"):
            self.select()
        self.argv["model"] = "example/second/release"
        self.binding["codex_thread_id"] = "a different owner"
        with self.assertRaisesRegex(ValueError, "bound to this Codex task"):
            self.select()
        self.binding["codex_thread_id"] = self.thread
        self.catalog[0]["enabled"] = False
        with self.assertRaisesRegex(ValueError, "is not active"):
            self.select()
        self.catalog[0]["enabled"] = True
        self.inbox = [{"id": "msg_queued"}]
        with self.assertRaisesRegex(ValueError, "queued work"):
            self.select()
        self.inbox = []
        self.permissions = [{"sessionID": self.session}]
        with self.assertRaisesRegex(ValueError, "waiting for input or permission"):
            self.select()
        self.permissions = []
        self.active[self.session] = {"type": "running"}
        with self.assertRaisesRegex(ValueError, "session is active"):
            self.select()
        self.assertEqual(self.posts, [])

    def test_changed_owner_before_post(self):
        self.read_binding.side_effect = iter([self.binding, dict(self.binding, binding_id="new generation")])
        with self.assertRaisesRegex(ValueError, "binding changed"):
            self.select()
        self.assertEqual(self.posts, [])

    def test_unconfirmed_readback_and_lost_response(self):
        self.ignore_switch = True
        with self.assertRaisesRegex(RuntimeError, "selection is unconfirmed"):
            self.select()
        self.assertEqual(len(self.posts), 1)
        self.ignore_switch = False
        self.lose_reply = True
        with self.assertRaisesRegex(RuntimeError, "selection is unconfirmed"):
            self.select()
        self.assertEqual(len(self.posts), 2)
        self.assertEqual(self.select()["state"], "unchanged")
        self.assertEqual(len(self.posts), 2)


if __name__ == "__main__":
    unittest.main()
