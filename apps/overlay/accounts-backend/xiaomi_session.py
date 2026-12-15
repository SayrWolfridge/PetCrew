"""Current-user DPAPI storage for the Xiaomi console cookie header."""
from __future__ import annotations

import ctypes
import os
import tempfile
from ctypes import wintypes
from pathlib import Path
from typing import Callable

_CRYPTPROTECT_UI_FORBIDDEN = 0x1


class _DataBlob(ctypes.Structure):
    _fields_ = [("cbData", wintypes.DWORD), ("pbData", ctypes.POINTER(ctypes.c_byte))]


def _blob(value: bytes) -> tuple[_DataBlob, ctypes.Array]:
    buffer = ctypes.create_string_buffer(value, len(value))
    return _DataBlob(len(value), ctypes.cast(buffer, ctypes.POINTER(ctypes.c_byte))), buffer


def _dpapi_transform(value: bytes, *, decrypt: bool) -> bytes:
    if os.name != "nt":
        raise OSError("DPAPI is available only on Windows")
    source, _keepalive = _blob(value)
    output = _DataBlob()
    crypt32 = ctypes.WinDLL("crypt32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    data_blob_pointer = ctypes.POINTER(_DataBlob)
    crypt32.CryptProtectData.argtypes = [
        data_blob_pointer, wintypes.LPCWSTR, data_blob_pointer, ctypes.c_void_p,
        ctypes.c_void_p, wintypes.DWORD, data_blob_pointer,
    ]
    crypt32.CryptProtectData.restype = wintypes.BOOL
    crypt32.CryptUnprotectData.argtypes = [
        data_blob_pointer, ctypes.POINTER(wintypes.LPWSTR), data_blob_pointer,
        ctypes.c_void_p, ctypes.c_void_p, wintypes.DWORD, data_blob_pointer,
    ]
    crypt32.CryptUnprotectData.restype = wintypes.BOOL
    kernel32.LocalFree.argtypes = [ctypes.c_void_p]
    kernel32.LocalFree.restype = ctypes.c_void_p
    if decrypt:
        ok = crypt32.CryptUnprotectData(
            ctypes.byref(source), None, None, None, None,
            _CRYPTPROTECT_UI_FORBIDDEN, ctypes.byref(output),
        )
    else:
        ok = crypt32.CryptProtectData(
            ctypes.byref(source), None, None, None, None,
            _CRYPTPROTECT_UI_FORBIDDEN, ctypes.byref(output),
        )
    if not ok:
        raise OSError("DPAPI operation failed")
    try:
        return ctypes.string_at(output.pbData, output.cbData)
    finally:
        kernel32.LocalFree(ctypes.cast(output.pbData, ctypes.c_void_p))


def _default_normalize(cookie: str) -> str:
    """Use the Xiaomi source contract when it has been integrated."""
    try:
        from xiaomi_probe import normalize_cookie
    except ImportError:
        raise ValueError("invalid cookie") from None
    normalized = normalize_cookie(cookie)
    if not isinstance(normalized, str) or not normalized:
        raise ValueError("invalid cookie")
    return normalized


def _atomic_write(path: Path, encrypted: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=path.parent)
    try:
        if os.name != "nt":
            os.chmod(temp_name, 0o600)
        with os.fdopen(fd, "wb") as stream:
            stream.write(encrypted)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temp_name, path)
    finally:
        try:
            os.unlink(temp_name)
        except FileNotFoundError:
            pass


def save_cookie(
    cookie: str,
    path: Path | str | None = None,
    *,
    encrypt: Callable[[bytes], bytes] | None = None,
    normalize: Callable[[str], str] | None = None,
) -> None:
    """Validate and atomically persist a cookie as current-user DPAPI bytes."""
    try:
        if not isinstance(cookie, str) or not cookie or len(cookie) > 16_384:
            raise ValueError
        normalized = (normalize or _default_normalize)(cookie)
        if not isinstance(normalized, str) or not normalized:
            raise ValueError
        payload = normalized.encode("utf-8")
        encrypted = (encrypt or (lambda data: _dpapi_transform(data, decrypt=False)))(payload)
        if not isinstance(encrypted, bytes) or not encrypted:
            raise OSError
        if path is None:
            path = Path(__file__).resolve().parents[2] / "artifacts" / "subscriptions" / "xiaomi-session.dpapi"
        _atomic_write(Path(path), encrypted)
    except Exception:
        raise ValueError("Xiaomi session could not be saved") from None


def load_cookie(
    path: Path | str | None = None,
    *,
    decrypt: Callable[[bytes], bytes] | None = None,
    normalize: Callable[[str], str] | None = None,
) -> str | None:
    """Return a validated cookie for an in-process source read, or None."""
    if path is None:
        path = Path(__file__).resolve().parents[2] / "artifacts" / "subscriptions" / "xiaomi-session.dpapi"
    try:
        encrypted = Path(path).read_bytes()
        if not encrypted or len(encrypted) > 32_768:
            return None
        payload = (decrypt or (lambda data: _dpapi_transform(data, decrypt=True)))(encrypted)
        cookie = payload.decode("utf-8")
        if normalize is not None:
            cookie = normalize(cookie)
        return cookie if isinstance(cookie, str) and cookie else None
    except Exception:
        return None


def configured(path: Path | str | None = None, *, decrypt=None, normalize=None) -> bool:
    return load_cookie(path, decrypt=decrypt, normalize=normalize) is not None
