"""Launch compatibility for the approved standalone V2 installation path."""
from __future__ import annotations

import json
import ctypes
import urllib.parse
import os
from pathlib import Path


def standalone_v2_path() -> Path | None:
    root = os.environ.get('LOCALAPPDATA') if os.name == 'nt' else None
    if not root:
        return None
    path = Path(root) / 'Programs' / 'OpenCodeCLI' / 'opencode.exe'
    return path if path.is_absolute() and path.is_file() else None


def configure_launch(binary: str, host: str, port: str, environment: dict[str, str],
                     password: str, *, register: bool = False) -> list[str]:
    installed = standalone_v2_path()
    normalize = lambda path: os.path.normcase(os.path.abspath(path))
    v2 = installed is not None and normalize(binary) == normalize(installed)
    command = [binary, 'serve']
    environment['OPENCODE_SERVER_PASSWORD'] = password
    if v2:
        environment.pop('OPENCODE_SERVER_USERNAME', None)
        if register:
            command.append('--service')
            # The registered child generates its own credential; never pass
            # the independent Reader bearer key across that boundary.
            for key in ('OPENCODE_PASSWORD', 'OPENCODE_SERVER_PASSWORD', 'OPENCODE_BRIDGE_PASSWORD'):
                environment.pop(key, None)
        else:
            environment['OPENCODE_PASSWORD'] = password
    return command + ['--hostname', host, '--port', port]


def service_registration_path(environment: dict[str, str]) -> Path:
    configured = environment.get('XDG_STATE_HOME')
    state = Path(configured) if configured else Path.home() / '.local' / 'state'
    if not state.is_absolute():
        raise RuntimeError('OpenCode service state directory must be absolute')
    return state / 'opencode' / 'service.json'


def registered_child_password(path: Path, process, port: str) -> str:
    """Read the official record only for the current owned live child."""
    if process is None or process.poll() is not None:
        raise RuntimeError('OpenCode V2 registered child is unavailable')
    try:
        with path.open('rb') as stream:
            data = stream.read(8193)
        if len(data) > 8192:
            raise ValueError('service record too large')
        record = json.loads(data)
    except (OSError, ValueError):
        raise RuntimeError('OpenCode V2 service registration is unavailable') from None
    if (not isinstance(record, dict)
            or type(record.get('pid')) is not int or record['pid'] != process.pid
            or record.get('url') != f'http://127.0.0.1:{port}'
            or not isinstance(record.get('version'), str) or not record['version'].startswith('2.')
            or process.poll() is not None):
        raise RuntimeError('OpenCode V2 service registration does not match the current child')
    password = record.get('password')
    if not isinstance(password, str) or not password or len(password) > 512:
        raise RuntimeError('OpenCode V2 registered child has no usable credential')
    return password


class RegisteredProcess:
    """Non-owning process reference: deliberately has no terminate method."""

    def __init__(self, pid: int):
        self.pid = pid

    def poll(self):
        if os.name != 'nt':
            try:
                os.kill(self.pid, 0)
                return None
            except OSError:
                return 0
        kernel = ctypes.WinDLL('kernel32', use_last_error=True)
        kernel.OpenProcess.argtypes = [ctypes.c_uint32, ctypes.c_int, ctypes.c_uint32]
        kernel.OpenProcess.restype = ctypes.c_void_p
        kernel.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
        kernel.WaitForSingleObject.restype = ctypes.c_uint32
        kernel.CloseHandle.argtypes = [ctypes.c_void_p]
        kernel.CloseHandle.restype = ctypes.c_int
        handle = kernel.OpenProcess(0x00100000, False, self.pid)
        if not handle:
            return 0
        try:
            return None if kernel.WaitForSingleObject(handle, 0) == 0x102 else 0
        finally:
            kernel.CloseHandle(handle)


def registered_service_connection(environment: dict[str, str]):
    """Read an existing official service without creating/replacing one.

    Missing is the only owned-child fallback. An existing invalid record fails
    closed so a live Desktop service can never be replaced by startup recovery.
    The returned password resolver revalidates the live PID and port per use.
    """
    path = service_registration_path(environment)
    try:
        with path.open('rb') as stream:
            raw = stream.read(8193)
    except FileNotFoundError:
        return None
    try:
        if len(raw) > 8192:
            raise ValueError()
        record = json.loads(raw)
        if not isinstance(record, dict):
            raise ValueError()
        pid = record.get('pid')
        url = record.get('url')
        parsed = urllib.parse.urlsplit(url) if isinstance(url, str) else None
        if (type(pid) is not int or pid <= 0 or parsed is None
                or parsed.scheme != 'http' or parsed.hostname != '127.0.0.1'
                or parsed.username or parsed.password or parsed.path
                or parsed.query or parsed.fragment or not parsed.port
                or url != f'http://127.0.0.1:{parsed.port}'):
            raise ValueError()
        process = RegisteredProcess(pid)
        # Also rejects a dead/reused PID without a matching credential record.
        registered_child_password(path, process, str(parsed.port))
        return url, process, path, str(parsed.port)
    except (ValueError, TypeError, RuntimeError):
        raise RuntimeError('Existing OpenCode service registration is not usable') from None
