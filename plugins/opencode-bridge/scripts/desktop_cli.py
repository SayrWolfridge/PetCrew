"""Bounded resolver for the user's currently active official Codex Desktop CLI."""
from __future__ import annotations

import json
import importlib
import os
from collections import deque
from pathlib import Path, PureWindowsPath
import re
import subprocess
import stat
import threading
import time

_HASH = re.compile(r"[0-9a-f]{16}\Z")
_MAX_JSON = 4096
_IDENTITY_PROBE_TIMEOUT = 20
_PROBE_LIMIT = 8192
_PHASE_LIMIT = 32
_PHASE_MAX_MS = 120000
_PHASE_LABELS = frozenset({
    "powershell_started", "security_module_begin", "security_module_end",
    "root_path_begin", "root_path_end", "process_catalog_begin", "process_catalog_end",
    "candidate_validation_begin", "candidate_validation_end", "owner_begin", "owner_end",
    "owner_error", "signature_begin", "signature_end", "signature_error",
    "identity_recheck_begin", "identity_recheck_end", "final_pid_recheck_begin",
    "final_pid_recheck_end", "verified",
})


def _default_diagnostic_sink(event: str, **fields) -> None:
    """Load the existing Bridge log sink only when a resolution is reported."""
    try:
        sink = getattr(importlib.import_module("opencode_relay"), "_append_log")
        sink(event, **fields)
    except Exception:
        # Diagnostics must never change resolver behavior.
        return


def _byte_count(value) -> int:
    return len(value) if isinstance(value, bytes) else 0


def _numeric_exit_code(value):
    return value if type(value) is int else None


def _windows_root(value: str | None) -> PureWindowsPath | None:
    if not isinstance(value, str):
        return None
    path = PureWindowsPath(value)
    if not path.is_absolute() or len(path.drive) != 2 or not path.drive[1] == ":":
        return None
    return path


def _anchor_root(anchor: Path, local_app_data: str | None) -> PureWindowsPath | None:
    local = _windows_root(local_app_data)
    candidate = PureWindowsPath(str(anchor))
    if local is None or not candidate.is_absolute():
        return None
    expected_parent = local / "OpenAI" / "Codex" / "bin"
    if (candidate.name != "codex.exe" or candidate.parent.parent != expected_parent
            or not _HASH.fullmatch(candidate.parent.name)):
        return None
    return expected_parent


def _ordinary_windows_path(path: PureWindowsPath, *, allow_missing_leaf: bool = False) -> bool:
    """Reject missing/reparse components; can be replaced in tests on non-Windows."""
    if os.name != "nt":
        return False
    current = Path(path.anchor)
    parts = path.parts[1:]
    missing_ok = False
    hash_index = len(parts) - 2
    leaf_index = len(parts) - 1
    for index, part in enumerate(parts):
        current = current / part
        try:
            st = current.lstat()
        except FileNotFoundError:
            if allow_missing_leaf and (missing_ok or index in {hash_index, leaf_index}):
                missing_ok = True
                continue
            return False
        except OSError:
            return False
        if current.is_symlink() or getattr(st, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400):
            return False
    return True


def _helper_path(system_root: str | None) -> Path | None:
    root = _windows_root(system_root)
    if root is None:
        return None
    return Path(str(root / "System32" / "WindowsPowerShell" / "v1.0" / "powershell.exe"))


def _run(argv, *, timeout, **kwargs):
    """Run a probe while retaining at most 8 KiB from each child stream."""
    limit = 8192
    proc = subprocess.Popen(argv, **kwargs)
    captured = {"stdout": bytearray(), "stderr": bytearray()}
    oversized = [False]
    def drain(name, stream):
        while True:
            chunk = stream.read(2048)
            if not chunk:
                break
            kept = captured[name]
            if len(kept) < limit + 1:
                kept.extend(chunk[:limit + 1 - len(kept)])
            if len(kept) > limit:
                oversized[0] = True
    readers = [threading.Thread(target=drain, args=(name, stream), daemon=True)
               for name in ("stdout", "stderr")
               if (stream := getattr(proc, name, None)) is not None]
    for thread in readers:
        thread.start()
    try:
        code = proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        proc.kill()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass
        for thread in readers:
            thread.join(timeout=2)
        exc = subprocess.TimeoutExpired(argv, timeout)
        exc.output = bytes(captured["stdout"])
        exc.stderr = bytes(captured["stderr"])
        raise exc
    finally:
        for thread in readers:
            if thread.is_alive():
                thread.join(timeout=2)
        for name in ("stdout", "stderr"):
            stream = getattr(proc, name, None)
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass
    if any(thread.is_alive() for thread in readers):
        raise OSError("probe_stream_incomplete")
    return subprocess.CompletedProcess(argv, code, bytes(captured["stdout"]), bytes(captured["stderr"]))


def _emit_identity_phases(stderr, sink) -> None:
    if not isinstance(stderr, bytes) or len(stderr) > _PROBE_LIMIT:
        return
    accepted = deque(maxlen=_PHASE_LIMIT)
    for line in stderr.splitlines():
        try:
            record = json.loads(line.decode("ascii"))
        except (UnicodeError, json.JSONDecodeError, RecursionError, ValueError):
            continue
        if (not isinstance(record, dict) or set(record) != {"stage", "elapsed_ms"}
                or not isinstance(record.get("stage"), str)
                or record["stage"] not in _PHASE_LABELS
                or type(record.get("elapsed_ms")) is not int
                or not 0 <= record["elapsed_ms"] <= _PHASE_MAX_MS):
            continue
        accepted.append(record)
    for record in accepted:
        try:
            sink("desktop_cli_identity_phase", stage=record["stage"], elapsed_ms=record["elapsed_ms"])
        except Exception:
            pass


def resolve_desktop_cli(anchor: Path, *, environ=None, helper_runner=None,
                        process_runner=None, ordinary_path=None, platform=None,
                        diagnostic_callback=None) -> Path | None:
    """Resolve and capability-check one current CLI. Returns None on any uncertainty."""
    started = time.monotonic()
    sink = diagnostic_callback if diagnostic_callback is not None else _default_diagnostic_sink
    helper_code = version_code = queue_code = None
    helper_out = helper_err = version_out = version_err = queue_out = queue_err = 0

    def finish(phase: str, reason: str, value=None, *, exit_code=None):
        try:
            sink("desktop_cli_resolution", phase=phase, reason=reason,
                 elapsed_ms=max(0, int((time.monotonic() - started) * 1000)),
                 exit_code=_numeric_exit_code(exit_code),
                 stdout_bytes=int(helper_out + version_out + queue_out),
                 stderr_bytes=int(helper_err + version_err + queue_err))
        except Exception:
            pass
        return value

    env = os.environ if environ is None else environ
    platform = os.name if platform is None else platform
    local = env.get("LOCALAPPDATA")
    root = _anchor_root(Path(anchor), local)
    system_root = env.get("SystemRoot")
    helper = _helper_path(system_root)
    if root is None or helper is None or platform != "nt":
        return finish("preflight", "environment_rejected")
    is_ordinary = ordinary_path or _ordinary_windows_path
    if not is_ordinary(PureWindowsPath(str(anchor)), allow_missing_leaf=True):
        return finish("preflight", "anchor_path_rejected")
    if not is_ordinary(PureWindowsPath(str(helper))):
        return finish("preflight", "helper_path_rejected")
    runner = helper_runner or _run
    script = Path(__file__).with_name("resolve_desktop_cli.ps1")
    try:
        result = runner([str(helper), "-NoLogo", "-NoProfile", "-NonInteractive", "-File",
                         str(script), "-NativeRoot", str(root)], timeout=_IDENTITY_PROBE_TIMEOUT,
                        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE, shell=False,
                        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    except subprocess.TimeoutExpired as exc:
        helper_out, helper_err = _byte_count(getattr(exc, "output", None)), _byte_count(getattr(exc, "stderr", None))
        _emit_identity_phases(getattr(exc, "stderr", None), sink)
        return finish("helper", "timeout")
    except Exception:
        return finish("helper", "exception")
    stdout = getattr(result, "stdout", None)
    helper_code = getattr(result, "returncode", None)
    helper_out = _byte_count(stdout)
    helper_err = _byte_count(getattr(result, "stderr", None))
    _emit_identity_phases(getattr(result, "stderr", None), sink)
    if helper_code != 0:
        return finish("helper", "nonzero", exit_code=helper_code)
    if not isinstance(stdout, bytes):
        return finish("helper", "empty")
    if not stdout:
        return finish("helper", "empty", exit_code=helper_code)
    if len(stdout) > _MAX_JSON:
        return finish("helper", "oversize", exit_code=helper_code)
    try:
        record = json.loads(stdout.decode("utf-8", errors="strict"))
    except (UnicodeError, json.JSONDecodeError):
        return finish("helper", "malformed", exit_code=helper_code)
    if (not isinstance(record, dict) or set(record) != {"executable", "desktop_pid", "cli_pid", "status"}
            or record.get("status") != "verified"
            or type(record.get("desktop_pid")) is not int or record["desktop_pid"] <= 0
            or type(record.get("cli_pid")) is not int or record["cli_pid"] <= 0
            or not isinstance(record.get("executable"), str)):
        return finish("helper", "schema", exit_code=helper_code)
    candidate = PureWindowsPath(record["executable"])
    if (not candidate.is_absolute() or candidate.name != "codex.exe"
            or candidate.parent.parent != root or not _HASH.fullmatch(candidate.parent.name)
            or not is_ordinary(candidate)):
        return finish("candidate", "path_rejected", exit_code=helper_code)
    probe = process_runner or _run
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    for args, expected in ((["--version"], "version"), (["queue", "--help"], "queue")):
        try:
            checked = probe([str(candidate), *args], timeout=3, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, shell=False,
                            creationflags=flags)
        except subprocess.TimeoutExpired as exc:
            if expected == "version":
                version_out, version_err = _byte_count(getattr(exc, "output", None)), _byte_count(getattr(exc, "stderr", None))
            else:
                queue_out, queue_err = _byte_count(getattr(exc, "output", None)), _byte_count(getattr(exc, "stderr", None))
            return finish(expected, "timeout")
        except Exception:
            return finish(expected, "exception")
        out = getattr(checked, "stdout", None)
        err = getattr(checked, "stderr", None)
        code = getattr(checked, "returncode", None)
        if expected == "version":
            version_code, version_out, version_err = code, _byte_count(out), _byte_count(err)
        else:
            queue_code, queue_out, queue_err = code, _byte_count(out), _byte_count(err)
        if code != 0:
            return finish(expected, "nonzero", exit_code=code)
        if not isinstance(out, bytes) or not isinstance(err, bytes):
            return finish(expected, "empty", exit_code=code)
        if len(out) > _PROBE_LIMIT or len(err) > _PROBE_LIMIT:
            return finish(expected, "oversize", exit_code=code)
        if expected == "version":
            if not re.search(rb"(?im)^codex-cli\s+\S+", out):
                return finish("version", "missing_capability", exit_code=code)
        elif not (re.search(rb"(?<!\S)--thread(?:\s|=|$)", out)
                  and re.search(rb"(?<!\S)--message(?:\s|=|$)", out)):
            return finish("queue", "missing_capability", exit_code=code)
    return finish("complete", "resolved", Path(record["executable"]), exit_code=queue_code)
