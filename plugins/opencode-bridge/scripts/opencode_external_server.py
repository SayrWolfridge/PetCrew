from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import threading
from pathlib import Path

from relay_runtime_factory import create_runtime_reader, create_native_anchor_reader
from opencode_relay import run_relay_forever
from opencode_launch import configure_launch, registered_child_password, service_registration_path, standalone_v2_path, registered_service_connection


SERVER_HOST = "127.0.0.1"
SERVER_PORT = "4098"


def _read_shared_password() -> str:
    password = os.environ.get("OPENCODE_BRIDGE_PASSWORD")
    if password:
        return password
    if os.name == "nt":
        import winreg

        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment") as key:
            value, _ = winreg.QueryValueEx(key, "OPENCODE_BRIDGE_PASSWORD")
        if isinstance(value, str) and value:
            return value
    raise RuntimeError("OPENCODE_BRIDGE_PASSWORD is not configured")


def _find_opencode() -> str:
    standalone = standalone_v2_path()
    if standalone is not None:
        return str(standalone)
    command = shutil.which("opencode")
    if command:
        command_path = Path(command)
        if os.name == "nt" and command_path.suffix.lower() in {".cmd", ".bat"}:
            native = command_path.parent / "node_modules" / "opencode-ai" / "bin" / "opencode.exe"
            if native.is_file():
                return str(native)
        return command

    if os.name == "nt":
        appdata = os.environ.get("APPDATA")
        if appdata:
            native = Path(appdata) / "npm" / "node_modules" / "opencode-ai" / "bin" / "opencode.exe"
            if native.is_file():
                return str(native)

    raise RuntimeError("opencode CLI is not available in PATH or the standard user npm installation")


def _server_log_path() -> Path:
    local_app_data = os.environ.get("LOCALAPPDATA")
    root = Path(local_app_data) if local_app_data else Path.home()
    return root / "opencode-bridge" / "server.log"


def _bridge_inline_config(existing: str | None) -> str:
    """Preserve inline overrides but disable Playwright MCP for headless Bridge."""
    try:
        config = json.loads(existing) if existing else {}
    except json.JSONDecodeError as error:
        raise RuntimeError("OPENCODE_CONFIG_CONTENT is not valid JSON") from error
    if not isinstance(config, dict):
        raise RuntimeError("OPENCODE_CONFIG_CONTENT must contain a JSON object")
    mcp = config.setdefault("mcp", {})
    if not isinstance(mcp, dict):
        raise RuntimeError("OPENCODE_CONFIG_CONTENT.mcp must be a JSON object")
    playwright = mcp.setdefault("playwright", {})
    if not isinstance(playwright, dict):
        raise RuntimeError("OPENCODE_CONFIG_CONTENT.mcp.playwright must be a JSON object")
    playwright["enabled"] = False
    return json.dumps(config, ensure_ascii=True, separators=(",", ":"))


def _opencode_server_healthy(password: str) -> bool:
    import opencode_bridge as bridge

    # A registered V2 service owns a separate credential.
    resolve = bridge.EXTERNAL_NATIVE_PASSWORD
    try:
        secret = resolve() if resolve is not None else password
        if not secret:
            return False
        result = bridge._health(secret, timeout=0.8)
    except Exception:
        return False
    return (isinstance(result, dict) and result.get("healthy") is True
            and (result.get("api_major") == 2 or
                 (isinstance(result.get("version"), str) and bool(result["version"]))))


def main() -> int:
    password = _read_shared_password()
    existing = registered_service_connection(os.environ.copy())
    os.environ["OPENCODE_BRIDGE_EXTERNAL_URL"] = existing[0] if existing else f"http://{SERVER_HOST}:{SERVER_PORT}"
    import opencode_bridge

    environment = os.environ.copy()
    environment["OPENCODE_CONFIG_CONTENT"] = _bridge_inline_config(
        environment.get("OPENCODE_CONFIG_CONTENT")
    )
    command = None if existing else configure_launch(_find_opencode(), SERVER_HOST, SERVER_PORT,
                               environment, password, register=True)
    registered = command is not None and "--service" in command
    process = None
    if existing:
        _, attached, registration, port = existing
        opencode_bridge.EXTERNAL_NATIVE_PASSWORD = lambda: registered_child_password(registration, attached, port)
        opencode_bridge.ensure_server()
    elif registered:
        registration = service_registration_path(environment)
        opencode_bridge.EXTERNAL_NATIVE_PASSWORD = (
            lambda: registered_child_password(registration, process, SERVER_PORT)
        )
    stop_event = threading.Event()
    reader_server = create_runtime_reader(password, opencode_bridge.handle_rpc)
    reader_server.opencode_health_probe = lambda: _opencode_server_healthy(password)
    reader_thread = threading.Thread(
        target=reader_server.serve_forever,
        kwargs={"poll_interval": 0.5},
        name="codex-return-reader",
        daemon=True,
    )
    reader_thread.start()
    relay_options = {"native_anchor_reader": create_native_anchor_reader()}
    relay_thread = threading.Thread(
        target=run_relay_forever,
        args=(stop_event,),
        kwargs=relay_options,
        name="petcrew-relay",
        daemon=True,
    )
    relay_thread.start()
    try:
        if existing:
            while attached.poll() is None:
                stop_event.wait(1.0)
            return 1
        log_path = _server_log_path()
        log_path.parent.mkdir(parents=True, exist_ok=True)
        with log_path.open("a", encoding="utf-8", buffering=1) as log_stream:
            options = dict(
                cwd=str(Path.home()),
                env=environment,
                stdin=subprocess.DEVNULL,
                stdout=log_stream,
                stderr=subprocess.STDOUT,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
            if registered:
                process = subprocess.Popen(command, **options)
                return process.wait()
            return subprocess.run(command, check=False, **options).returncode
    finally:
        if process is not None and process.poll() is None:
            try:
                process.terminate()
                process.wait(timeout=5)
            except (OSError, subprocess.TimeoutExpired):
                print("registered_opencode_child_shutdown_unconfirmed", file=sys.stderr)
        stop_event.set()
        relay_thread.join(timeout=2)
        reader_server.shutdown()
        reader_server.server_close()
        reader_thread.join(timeout=2)


if __name__ == "__main__":
    raise SystemExit(main())
