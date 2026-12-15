from __future__ import annotations

import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))
import desktop_queue

TARGET = "01a00000-0000-7000-8000-000000000123"


class NativeWakeHelperTests(unittest.TestCase):
    def test_uuid_only_hidden_protocol_call_and_platform_gate(self):
        calls = []
        with mock.patch.object(desktop_queue.os, "name", "nt"):
            result = desktop_queue.wake_native_thread(TARGET, launcher=lambda uri, **kw: calls.append((uri, kw)))
        self.assertEqual(result, {"accepted": True, "error_class": None})
        self.assertEqual(calls, [(f"codex://threads/wake/{TARGET}", {"show_cmd": 0})])
        self.assertEqual(desktop_queue.wake_native_thread("not-a-uuid"), {"accepted": False, "error_class": "invalid_target"})
        with mock.patch.object(desktop_queue.os, "name", "posix"):
            self.assertEqual(desktop_queue.wake_native_thread(TARGET), {"accepted": False, "error_class": "unsupported_platform"})

    def test_protocol_failure_is_sanitized(self):
        with mock.patch.object(desktop_queue.os, "name", "nt"):
            result = desktop_queue.wake_native_thread(TARGET, launcher=lambda *_args, **_kw: (_ for _ in ()).throw(OSError("private detail")))
        self.assertEqual(result, {"accepted": False, "error_class": "protocol_dispatch_failed"})
