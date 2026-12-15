"""Bounded, read-only Xiaomi MiMo Token Plan quota collector."""
from __future__ import annotations

import concurrent.futures
import datetime as dt
import hashlib
import json
import math
import os
from pathlib import Path
import re
import time
import urllib.error
import urllib.request

from quota_engine import utc_now

SOURCE = 'xiaomi-console'
USAGE_URL = 'https://platform.xiaomimimo.com/api/v1/tokenPlan/usage'
DETAIL_URL = 'https://platform.xiaomimimo.com/api/v1/tokenPlan/detail'
ALLOWED_COOKIE_NAMES = frozenset({
    'api-platform_serviceToken', 'userId', 'api-platform_ph', 'api-platform_slh',
})
MAX_RESPONSE_BYTES = 256 * 1024
REQUEST_TIMEOUT_SECONDS = 10
_CONTROL_RE = re.compile(r'[\x00-\x1f\x7f-\x9f]')


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class ProbeFailure(Exception):
    def __init__(self, code):
        self.code = code


def normalize_cookie(value):
    """Return only the approved cookie pairs, rejecting ambiguous input."""
    if not isinstance(value, str) or not value or _CONTROL_RE.search(value):
        raise ValueError('invalid cookie')
    value = re.sub(r'^cookie\s*:\s*', '', value, count=1, flags=re.IGNORECASE)
    found = {}
    seen = set()
    for segment in value.split(';'):
        segment = segment.strip()
        if not segment:
            continue
        if '=' not in segment:
            raise ValueError('invalid cookie')
        name, content = segment.split('=', 1)
        name, content = name.strip(), content.strip()
        if not name or not content or name in seen:
            raise ValueError('invalid cookie')
        seen.add(name)
        if name in ALLOWED_COOKIE_NAMES:
            found[name] = content
    if not found.get('api-platform_serviceToken') or not found.get('userId'):
        raise ValueError('invalid cookie')
    return '; '.join(f'{name}={found[name]}' for name in sorted(found))


def _cookie_from_file(path):
    try:
        value = json.loads(path.read_text(encoding='utf-8'))
    except (OSError, ValueError, UnicodeError):
        return None
    if isinstance(value, dict) and isinstance(value.get('cookie'), str):
        return value['cookie']
    return None


def get_cookie(session_path=None):
    """Read existing local access in the specified precedence order."""
    if session_path is not None:
        # The Accounts section binds quota identity to its current-user DPAPI session.
        # Do not silently borrow an environment or OpenCode profile cookie with another owner.
        try:
            from xiaomi_session import load_cookie
            value = load_cookie(session_path)
        except (ImportError, OSError, ValueError):
            value = None
        return value if isinstance(value, str) and value else None
    value = os.environ.get('MIMO_USAGE_COOKIE')
    if value:
        return value
    config_root = Path(os.environ.get('XDG_CONFIG_HOME') or (Path.home() / '.config'))
    value = _cookie_from_file(config_root / 'opencode' / 'opencode-quota' / 'mimo.json')
    if value:
        return value
    try:
        from xiaomi_session import load_cookie
        value = load_cookie(session_path)
    except (ImportError, OSError, ValueError):
        value = None
    return value if isinstance(value, str) and value else None


def _number(value):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    try:
        finite = math.isfinite(value)
    except (OverflowError, ValueError):
        return None
    if not finite or value < 0:
        return None
    return value


def _parse_period_end(value):
    if not isinstance(value, str) or _CONTROL_RE.search(value):
        return None
    try:
        parsed = dt.datetime.fromisoformat(value.replace('Z', '+00:00'))
    except ValueError:
        if re.fullmatch(r'\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}', value):
            try:
                parsed = dt.datetime.strptime(value, '%Y-%m-%d %H:%M:%S').replace(tzinfo=dt.timezone.utc)
            except ValueError:
                return None
        else:
            return None
    if parsed.tzinfo is None:
        if re.fullmatch(r'\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}', value):
            parsed = parsed.replace(tzinfo=dt.timezone.utc)
        else:
            return None
    return parsed.astimezone(dt.timezone.utc).isoformat(timespec='seconds').replace('+00:00', 'Z')


def _safe_plan(detail_data):
    if not isinstance(detail_data, dict):
        return ''
    parts = []
    for key in ('planName', 'planCode'):
        value = detail_data.get(key)
        if isinstance(value, str) and value.strip() and len(value) <= 80 and not _CONTROL_RE.search(value):
            parts.append(value.strip())
    return ' · '.join(parts)


def _identity(cookie):
    pairs = dict(part.split('=', 1) for part in cookie.split('; '))
    user_id = pairs['userId']
    digest = hashlib.sha256(user_id.encode('utf-8')).hexdigest()[:16]
    masked = ('•' * max(0, min(8, len(user_id) - 4))) + user_id[-4:]
    return f'xiaomi:{digest}', masked


def _base_row(identity, account, observed_at=None, error_code=None, plan='', detail_data=None):
    row = {
        'id': identity,
        'service': 'Xiaomi MiMo',
        'account': account,
        'label': 'Xiaomi MiMo Token Plan',
        'plan': plan,
        'source': SOURCE,
        'observed_at': observed_at,
        'error_code': error_code,
        'windows': [],
    }
    if isinstance(detail_data, dict):
        row['period_ends_at'] = _parse_period_end(detail_data.get('currentPeriodEnd'))
        expired = detail_data.get('expired')
        if isinstance(expired, bool):
            row['plan_expired'] = expired
    return row


def _error_row(identity, account, error_code):
    return _base_row(identity, account, error_code=error_code)


def _request_json(url, cookie):
    request = urllib.request.Request(url, method='GET', headers={
        'Cookie': cookie,
        'Accept': 'application/json',
        'Origin': 'https://platform.xiaomimimo.com',
        'Referer': 'https://platform.xiaomimimo.com/',
        'User-Agent': 'PetCrew-Quota-Monitor/0.1',
        'x-timeZone': 'UTC+00:00',
    })
    deadline = time.monotonic() + REQUEST_TIMEOUT_SECONDS
    try:
        with urllib.request.build_opener(NoRedirect).open(request, timeout=REQUEST_TIMEOUT_SECONDS) as response:
            chunks = []
            total = 0
            reader = getattr(response, 'read1', None) or response.read
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise ProbeFailure('xiaomi_timeout')
                response_socket = getattr(getattr(getattr(response, 'fp', None), 'raw', None), '_sock', None)
                if response_socket is not None:
                    response_socket.settimeout(min(REQUEST_TIMEOUT_SECONDS, remaining))
                chunk = reader(min(16 * 1024, MAX_RESPONSE_BYTES + 1 - total))
                if not chunk:
                    break
                chunks.append(chunk)
                total += len(chunk)
                if total > MAX_RESPONSE_BYTES:
                    raise ProbeFailure('xiaomi_schema_error')
            raw = b''.join(chunks)
    except ProbeFailure:
        raise
    except urllib.error.HTTPError as exc:
        if exc.code in (401, 403) or 300 <= exc.code < 400:
            raise ProbeFailure('xiaomi_auth_error') from None
        raise ProbeFailure('xiaomi_unavailable') from None
    except TimeoutError:
        raise ProbeFailure('xiaomi_timeout') from None
    except urllib.error.URLError as exc:
        # URLError.reason can contain local details; never propagate it.
        code = 'xiaomi_timeout' if isinstance(exc.reason, TimeoutError) else 'xiaomi_unavailable'
        raise ProbeFailure(code) from None
    except OSError:
        raise ProbeFailure('xiaomi_unavailable') from None
    try:
        decoded = json.loads(raw.decode('utf-8'))
    except (UnicodeError, ValueError):
        raise ProbeFailure('xiaomi_schema_error') from None
    if not isinstance(decoded, dict) or decoded.get('code') != 0 or not isinstance(decoded.get('data'), dict):
        if isinstance(decoded, dict) and decoded.get('code') in (401, 403):
            raise ProbeFailure('xiaomi_auth_error')
        raise ProbeFailure('xiaomi_schema_error')
    return decoded['data']


def _window(label, item, reset=None):
    used = _number(item.get('used'))
    limit = _number(item.get('limit'))
    remaining = limit - used if used is not None and limit is not None else None
    used_percent = None
    remaining_percent = None
    if used is not None and limit is not None and limit > 0:
        used_percent = max(0.0, min(100.0, used / limit * 100.0))
        remaining_percent = max(0.0, min(100.0, 100.0 - used_percent))
    return {
        'label': label,
        'used': used,
        'limit': limit,
        'remaining': remaining,
        'unit': 'Credits',
        'used_percent': used_percent,
        'remaining_percent': remaining_percent,
        'window_minutes': None,
        'resets_at': reset,
        'reset_label': 'Сброс' if label == 'Месячный лимит' else None,
    }


def _items(container):
    if not isinstance(container, dict) or not isinstance(container.get('items'), list):
        return []
    return [item for item in container['items'] if isinstance(item, dict)]


def normalize_usage(data, detail_data, identity, account):
    windows = []
    month = next((item for item in _items(data.get('monthUsage')) if item.get('name') == 'month_total_token'), None)
    if month is not None:
        windows.append(_window('Месячный лимит', month))
    usage_items = _items(data.get('usage'))
    for source_name, label in (
        ('plan_total_token', 'Общий лимит плана'),
        ('compensation_total_token', 'Компенсация'),
    ):
        selected = next((item for item in usage_items if item.get('name') == source_name), None)
        if selected is not None:
            windows.append(_window(label, selected))
    if not windows or not any(window['used'] is not None or window['limit'] is not None for window in windows):
        raise ProbeFailure('xiaomi_schema_error')
    observed = utc_now()
    row = _base_row(identity, account, observed_at=observed, plan=_safe_plan(detail_data), detail_data=detail_data)
    row['windows'] = windows
    return row


def collect_xiaomi(session_path=None):
    try:
        raw_cookie = get_cookie(session_path)
    except Exception:
        return [_error_row('xiaomi:unavailable', 'Уточняется', 'xiaomi_unavailable')]
    if not raw_cookie:
        return [_error_row('xiaomi:unavailable', 'Уточняется', 'xiaomi_login_required')]
    try:
        cookie = normalize_cookie(raw_cookie)
        identity, account = _identity(cookie)
    except (ValueError, TypeError, UnicodeError):
        return [_error_row('xiaomi:unavailable', 'Уточняется', 'xiaomi_auth_error')]
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            usage_future = pool.submit(_request_json, USAGE_URL, cookie)
            detail_future = pool.submit(_request_json, DETAIL_URL, cookie)
            usage_data = usage_future.result()
            try:
                detail_data = detail_future.result()
            except ProbeFailure:
                detail_data = {}
        return [normalize_usage(usage_data, detail_data, identity, account)]
    except ProbeFailure as exc:
        return [_error_row(identity, account, exc.code)]
    except Exception:
        return [_error_row(identity, account, 'xiaomi_unavailable')]
