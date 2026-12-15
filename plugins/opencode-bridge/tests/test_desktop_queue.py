from __future__ import annotations

import io
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))

import desktop_queue


SOURCE = "01a00000-0000-7000-8000-bde56cf77467"
MESSAGE = "01a00000-0000-7000-8000-6fa30b6bc173"


class FakeProcess:
    def __init__(self, stdout=b"", stderr=b"", exit_code=0, *, timeout=False):
        self.stdout = io.BytesIO(stdout)
        self.stderr = io.BytesIO(stderr)
        self.exit_code = exit_code
        self.timeout = timeout
        self.killed = False
        self.wait_calls = 0

    def wait(self, timeout=None):
        self.wait_calls += 1
        if self.timeout and self.wait_calls == 1:
            raise subprocess.TimeoutExpired("child", timeout)
        return self.exit_code

    def kill(self):
        self.killed = True


class DesktopQueueTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.exe = self.root / "codex.exe"
        self.exe.touch()
        self.config = self.root / "desktop-queue.json"

    def tearDown(self):
        self.temp.cleanup()

    def write_config(self, **updates):
        payload = {
            "schema_version": 1,
            "enabled": True,
            "codex_executable": str(self.exe),
            "source_task_ids": [SOURCE],
            "paused_source_task_ids": [],
        }
        payload.update(updates)
        self.config.write_text(json.dumps(payload), encoding="utf-8")

    def test_config_allows_exact_enabled_source(self):
        self.write_config()
        self.assertEqual(desktop_queue.config_for_source(SOURCE, self.config), self.exe)

    def test_default_config_path_and_missing_localappdata(self):
        with mock.patch.dict(os.environ, {"LOCALAPPDATA": str(self.root)}):
            self.write_config()
            default_path = self.root / "opencode-bridge" / "relay" / "desktop-queue.json"
            default_path.parent.mkdir(parents=True)
            self.config.replace(default_path)
            self.assertEqual(desktop_queue.config_for_source(SOURCE), self.exe)
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertIsNone(desktop_queue.config_for_source(SOURCE))

    def test_all_bound_mode_needs_no_source_allowlist(self):
        self.write_config(all_bound_sources=True, source_task_ids=[])
        self.assertEqual(desktop_queue.config_for_source(SOURCE, self.config), self.exe)
        self.assertEqual(desktop_queue.config_for_source(MESSAGE, self.config), self.exe)
        self.assertIsNone(desktop_queue.config_for_source("*", self.config))

    def test_false_general_mode_preserves_legacy_allowlist(self):
        self.write_config(all_bound_sources=False)
        self.assertEqual(desktop_queue.config_for_source(SOURCE, self.config), self.exe)
        self.assertIsNone(desktop_queue.config_for_source(MESSAGE, self.config))

    def test_general_mode_respects_off_pause_and_strict_schema(self):
        for variant in [dict(enabled=False), dict(paused_source_task_ids=[SOURCE]),
                        dict(all_bound_sources=1), dict(all_bound_sources="true"),
                        dict(all_bound_sources=None), dict(source_task_ids=["*"]),
                        dict(paused_source_task_ids=["*"]), dict(unexpected=True)]:
            with self.subTest(variant=variant):
                settings = dict(all_bound_sources=True, source_task_ids=[])
                settings.update(variant)
                self.write_config(**settings)
                self.assertIsNone(desktop_queue.config_for_source(SOURCE, self.config))

    def test_invalid_config_and_source_gates_fail_closed(self):
        variants = [
            {"schema_version": 2},
            {"enabled": 1},
            {"enabled": False},
            {"codex_executable": str(self.root / "missing.exe")},
            {"codex_executable": str(self.root / "codex.cmd")},
            {"codex_executable": "relative.exe"},
            {"source_task_ids": ["not-a-uuid"]},
            {"paused_source_task_ids": [SOURCE]},
            {"unexpected": True},
        ]
        for variant in variants:
            with self.subTest(variant=variant):
                self.write_config(**variant)
                self.assertIsNone(desktop_queue.config_for_source(SOURCE, self.config))
        self.write_config()
        self.assertIsNone(desktop_queue.config_for_source(MESSAGE, self.config))
        self.assertIsNone(desktop_queue.config_for_source(SOURCE.upper(), self.config))

    def test_codex_executable_mode_defaults_to_pinned_and_accepts_explicit_pinned(self):
        self.write_config()
        self.assertEqual(desktop_queue.config_for_source(SOURCE, self.config), self.exe)
        self.write_config(codex_executable_mode="pinned")
        self.assertEqual(desktop_queue.config_for_source(SOURCE, self.config), self.exe)

    def test_managed_mode_resolves_only_after_source_and_pause_gates(self):
        selected = self.root / "current" / "codex.exe"
        with mock.patch.object(desktop_queue.desktop_cli, "resolve_desktop_cli", return_value=selected) as resolve:
            self.write_config(codex_executable_mode="desktop_managed")
            self.assertEqual(desktop_queue.config_for_source(SOURCE, self.config), selected)
            resolve.assert_called_once_with(self.exe)
            for variant in ({"enabled": False}, {"paused_source_task_ids": [SOURCE]},
                            {"source_task_ids": [MESSAGE]}):
                self.write_config(codex_executable_mode="desktop_managed", **variant)
                self.assertIsNone(desktop_queue.config_for_source(SOURCE, self.config))
            resolve.assert_called_once()

    def test_managed_mode_uses_current_resolver_when_historical_anchor_is_missing_or_retained(self):
        current = self.root / "new-hash" / "codex.exe"
        self.write_config(codex_executable_mode="desktop_managed")
        self.exe.unlink()
        with mock.patch.object(desktop_queue.desktop_cli, "resolve_desktop_cli", return_value=current) as resolve:
            self.assertEqual(desktop_queue.config_for_source(SOURCE, self.config), current)
            resolve.assert_called_once_with(self.exe)
            resolve.reset_mock()
            self.exe.touch()
            self.assertEqual(desktop_queue.config_for_source(SOURCE, self.config), current)
            resolve.assert_called_once_with(self.exe)

    def test_mode_config_rejects_null_boolean_other_and_unknown_keys(self):
        for value in (None, True, False, "other", [], {}):
            with self.subTest(value=value):
                self.write_config(codex_executable_mode=value)
                self.assertIsNone(desktop_queue.config_for_source(SOURCE, self.config))
        self.write_config(extra=True)
        self.assertIsNone(desktop_queue.config_for_source(SOURCE, self.config))

    def test_oversized_config_is_rejected_without_unbounded_read(self):
        self.config.write_bytes(b" " * (desktop_queue.MAX_CONFIG_BYTES + 1))
        self.assertIsNone(desktop_queue.config_for_source(SOURCE, self.config))

    def _submit(self, process, captured=None, **kwargs):
        def factory(argv, **options):
            if captured is not None:
                captured.update(argv=argv, options=options)
            return process
        return desktop_queue.submit_queue(
            self.exe, SOURCE, "private prompt", self.root,
            process_factory=factory, **kwargs,
        )

    def test_success_uses_exact_argv_hidden_process_and_sanitized_evidence(self):
        proc = FakeProcess(f"Queued message {MESSAGE} for thread {SOURCE}.\n".encode(), b"private stderr")
        captured = {}
        evidence = self._submit(proc, captured)
        self.assertTrue(evidence.accepted)
        self.assertEqual(evidence.queue_message_id, MESSAGE)
        self.assertTrue(evidence.spawned)
        self.assertEqual(captured["argv"], [str(self.exe), "queue", "--thread", SOURCE,
                                             "--message", "private prompt"])
        options = captured["options"]
        self.assertEqual(options["cwd"], str(self.root))
        self.assertIs(options["stdin"], subprocess.DEVNULL)
        self.assertIs(options["stdout"], subprocess.PIPE)
        self.assertIs(options["stderr"], subprocess.PIPE)
        self.assertIs(options["shell"], False)
        self.assertEqual(options["creationflags"], getattr(subprocess, "CREATE_NO_WINDOW", 0)
                         if os.name == "nt" else 0)
        self.assertNotIn("private", repr(evidence))

    def test_foreign_multiple_malformed_and_nonzero_receipts_are_not_accepted(self):
        cases = [
            (f"Queued message {MESSAGE} for thread {MESSAGE}.\n".encode(), 0, "foreign_receipt"),
            ((f"Queued message {MESSAGE} for thread {SOURCE}.\n" * 2).encode(), 0, "invalid_receipt"),
            (b"private raw output\n", 0, "invalid_receipt"),
            (f"Queued message {MESSAGE} for thread {SOURCE}.\n".encode(), 7, "nonzero_exit"),
        ]
        for stdout, code, error in cases:
            with self.subTest(error=error, stdout=stdout[:20]):
                evidence = self._submit(FakeProcess(stdout, exit_code=code))
                self.assertFalse(evidence.accepted)
                self.assertEqual(evidence.error_class, error)
                self.assertNotIn("private", repr(evidence))
                self.assertNotIn("Queued", repr(evidence))

    def test_oversized_stdout_or_stderr_fails_closed(self):
        for kwargs in ({"stdout": b"x" * (desktop_queue.MAX_STREAM_BYTES + 1)},
                       {"stderr": b"x" * (desktop_queue.MAX_STREAM_BYTES + 1)}):
            with self.subTest(stream=list(kwargs)):
                evidence = self._submit(FakeProcess(**kwargs))
                self.assertEqual(evidence.error_class, "output_too_large")
                self.assertFalse(evidence.accepted)

    def test_timeout_kills_exact_child_and_returns_no_output(self):
        proc = FakeProcess(b"secret prompt/output", timeout=True)
        evidence = self._submit(proc, timeout_seconds=0.01)
        self.assertTrue(proc.killed)
        self.assertEqual(proc.wait_calls, 2)
        self.assertEqual(evidence.error_class, "timeout")
        self.assertTrue(evidence.spawned)
        self.assertNotIn("secret", repr(evidence))

    def test_pre_spawn_exception_is_distinct(self):
        def fail(*args, **kwargs):
            raise OSError("secret executable path")
        evidence = desktop_queue.submit_queue(self.exe, SOURCE, "private prompt", self.root,
                                              process_factory=fail)
        self.assertFalse(evidence.spawned)
        self.assertEqual(evidence.error_class, "spawn_failed")
        self.assertNotIn("secret", repr(evidence))

    def test_invalid_or_oversized_prompt_and_nonfinite_timeout_do_not_spawn(self):
        calls = []

        def factory(*args, **kwargs):
            calls.append(args)
            raise AssertionError("must not spawn")

        for timeout in (0, -1, math.inf, -math.inf, math.nan, True):
            evidence = desktop_queue.submit_queue(
                self.exe, SOURCE, "safe", self.root,
                timeout_seconds=timeout, process_factory=factory,
            )
            self.assertEqual(evidence.error_class, "invalid_request")
            self.assertFalse(evidence.spawned)
        too_large = "я" * (desktop_queue.MAX_PROMPT_BYTES // 2 + 1)
        evidence = desktop_queue.submit_queue(
            self.exe, SOURCE, too_large, self.root, process_factory=factory,
        )
        self.assertEqual(evidence.error_class, "invalid_request")
        self.assertEqual(calls, [])

    def test_real_child_drains_both_pipe_buffers_and_rejects_oversize(self):
        child_holder = []

        def child_factory(argv, **options):
            code = (
                "import sys; "
                "sys.stdout.write('o' * 200000); sys.stdout.flush(); "
                "sys.stderr.write('e' * 200000); sys.stderr.flush()"
            )
            child = subprocess.Popen([sys.executable, "-c", code], **options)
            child_holder.append(child)
            return child

        evidence = desktop_queue.submit_queue(
            self.exe, SOURCE, "bounded prompt", self.root,
            timeout_seconds=5, process_factory=child_factory,
        )
        self.assertEqual(evidence.error_class, "output_too_large")
        self.assertTrue(evidence.spawned)
        self.assertEqual(child_holder[0].poll(), 0)

    def test_real_child_timeout_is_killed_and_reaped(self):
        child_holder = []

        def child_factory(argv, **options):
            child = subprocess.Popen(
                [sys.executable, "-c", "import time; time.sleep(30)"], **options,
            )
            child_holder.append(child)
            return child

        evidence = desktop_queue.submit_queue(
            self.exe, SOURCE, "bounded prompt", self.root,
            timeout_seconds=0.1, process_factory=child_factory,
        )
        self.assertEqual(evidence.error_class, "timeout")
        self.assertTrue(evidence.spawned)
        self.assertIsNotNone(child_holder[0].poll())


if __name__ == "__main__":
    unittest.main()
