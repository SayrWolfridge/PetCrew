from __future__ import annotations

import json
from pathlib import Path, PureWindowsPath
import subprocess
import sys
import unittest
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))
import desktop_cli

LOCAL = r"C:\Profiles\Owner\AppData\Local"
ROOT = LOCAL + r"\OpenAI\Codex\bin"
ANCHOR = ROOT + r"\0123456789abcdef\codex.exe"
CANDIDATE = ROOT + r"\fedcba9876543210\codex.exe"


def valid_record():
    return {"executable": CANDIDATE, "desktop_pid": 12, "cli_pid": 13, "status": "verified"}


def resolve(stderr, *, callback=None, helper=None):
    events = []
    def sink(event, **fields):
        events.append((event, fields))
        if callback:
            callback(event, **fields)
    result = SimpleNamespace(returncode=0, stdout=json.dumps(valid_record()).encode(), stderr=stderr)
    kwargs = dict(environ={"LOCALAPPDATA": LOCAL, "SystemRoot": r"C:\Windows"},
                  helper_runner=helper or (lambda *_a, **_k: result),
                  process_runner=lambda *_a, **_k: SimpleNamespace(returncode=0, stdout=b"codex-cli 1", stderr=b""),
                  ordinary_path=lambda *_a, **_k: True, platform="nt", diagnostic_callback=sink)
    # Capability probes use version then queue output.
    calls = [0]
    def probes(*_a, **_k):
        calls[0] += 1
        return SimpleNamespace(returncode=0, stdout=b"codex-cli 1" if calls[0] == 1 else b"--thread --message", stderr=b"")
    kwargs["process_runner"] = probes
    return desktop_cli.resolve_desktop_cli(Path(ANCHOR), **kwargs), events


class IdentityPhaseTelemetryTests(unittest.TestCase):
    def test_success_markers_emit_sanitized_events_and_summary(self):
        raw = b'{"stage":"powershell_started","elapsed_ms":0}\n{"stage":"verified","elapsed_ms":123}\n'
        result, events = resolve(raw)
        self.assertEqual(result, Path(CANDIDATE))
        self.assertEqual([e for e, _ in events], ["desktop_cli_identity_phase"] * 2 + ["desktop_cli_resolution"])
        self.assertEqual(events[1][1], {"stage": "verified", "elapsed_ms": 123})

    def test_timeout_preserves_last_entered_phase_through_real_bounded_runner(self):
        code = "import sys,time; sys.stderr.write('{\\\"stage\\\":\\\"owner_begin\\\",\\\"elapsed_ms\\\":77}\\n'); sys.stderr.flush(); time.sleep(5)"
        with self.assertRaises(subprocess.TimeoutExpired) as caught:
            desktop_cli._run([sys.executable, "-c", code], timeout=0.2, stdin=subprocess.DEVNULL,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, shell=False, creationflags=0)
        self.assertIn(b'"stage":"owner_begin"', caught.exception.stderr)
        result, events = resolve(caught.exception.stderr, helper=lambda *_a, **_k: (_ for _ in ()).throw(
            subprocess.TimeoutExpired("private argv", 20, stderr=caught.exception.stderr)))
        self.assertIsNone(result)
        self.assertEqual(events[0], ("desktop_cli_identity_phase", {"stage": "owner_begin", "elapsed_ms": 77}))
        self.assertEqual(events[-1][1]["reason"], "timeout")

    def test_malformed_unknown_secret_and_extra_fields_are_ignored(self):
        lines = [b'{"stage":"unknown","elapsed_ms":1}',
                 b'{"stage":"owner_begin","elapsed_ms":1,"extra":"SECRET"}',
                 b'{"stage":"owner_begin","elapsed_ms":true}',
                 b'{"stage":"owner_begin","elapsed_ms":1} trailing SECRET',
                 b'{"stage":"owner_begin","elapsed_ms":1,"secret":"SECRET"}']
        result, events = resolve(b"\n".join(lines))
        self.assertEqual(result, Path(CANDIDATE))
        self.assertEqual([e for e, _ in events], ["desktop_cli_resolution"])
        self.assertNotIn("SECRET", repr(events))

    def test_unhashable_stages_and_deep_or_oversized_json_are_ignored(self):
        lines = [b'{"stage":[],"elapsed_ms":1}', b'{"stage":{},"elapsed_ms":1}',
                 b'[' * 1100 + b'0' + b']' * 1100,
                 b'{"stage":"verified","elapsed_ms":' + b'9' * 5000 + b'}',
                 b'{"stage":"verified","elapsed_ms":9}']
        result, events = resolve(b"\n".join(lines))
        self.assertEqual(result, Path(CANDIDATE))
        self.assertEqual(events[0], ("desktop_cli_identity_phase", {"stage": "verified", "elapsed_ms": 9}))
        self.assertEqual(events[-1][0], "desktop_cli_resolution")

    def test_emits_last_32_valid_records_and_preserves_terminal_phase(self):
        rows = [json.dumps({"stage": "owner_begin", "elapsed_ms": index}).encode()
                for index in range(32)]
        rows.extend([b'{"stage":"owner_end","elapsed_ms":32}',
                     b'{"stage":"verified","elapsed_ms":33}'])
        result, events = resolve(b"\n".join(rows))
        phases = [fields for event, fields in events if event == "desktop_cli_identity_phase"]
        self.assertEqual(result, Path(CANDIDATE))
        self.assertEqual(len(phases), desktop_cli._PHASE_LIMIT)
        self.assertEqual(phases[0], {"stage": "owner_begin", "elapsed_ms": 2})
        self.assertEqual(phases[-1], {"stage": "verified", "elapsed_ms": 33})

    def test_oversize_and_excess_marker_count_are_bounded(self):
        result, events = resolve(b'{"stage":"verified","elapsed_ms":2}\n' * 160)
        self.assertEqual(result, Path(CANDIDATE))
        self.assertEqual(sum(e == "desktop_cli_identity_phase" for e, _ in events), desktop_cli._PHASE_LIMIT)
        result, events = resolve(b"x" * (desktop_cli._PROBE_LIMIT + 1))
        self.assertEqual(result, Path(CANDIDATE))
        self.assertFalse(any(e == "desktop_cli_identity_phase" for e, _ in events))

    def test_sink_failure_does_not_change_success(self):
        result, _ = resolve(b'{"stage":"verified","elapsed_ms":2}',
                            callback=lambda *_a, **_k: (_ for _ in ()).throw(RuntimeError("SECRET")))
        self.assertEqual(result, Path(CANDIDATE))


if __name__ == "__main__":
    unittest.main()
