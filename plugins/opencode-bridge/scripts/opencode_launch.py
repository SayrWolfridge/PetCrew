"""Launch compatibility for the approved standalone V2 installation path."""
from __future__ import annotations

import json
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
