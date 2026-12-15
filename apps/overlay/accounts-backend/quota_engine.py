"""Bounded quota collectors with per-source refresh and a private last-good cache."""
from __future__ import annotations

import copy
import datetime as dt
import json
import math
import os
from pathlib import Path
import threading
import time

from codex_probe import read_account


def utc_now():
    return dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def iso_reset(value):
    if isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value):
        try:
            return dt.datetime.fromtimestamp(value, dt.timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")
        except (ValueError, OSError, OverflowError):
            pass
    return None


def percent(value):
    return float(value) if isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value) and value >= 0 else None


def normalize_codex(result):
    identity = result.get("account") or {}
    quota = result.get("quota") or {}
    if not identity.get("email"):
        raise ValueError("account_identity_missing")
    groups = quota.get("rateLimitsByLimitId") or {"codex": quota.get("rateLimits") or {}}
    windows = []
    for key, bucket in groups.items():
        for slot in ("primary", "secondary"):
            window = bucket.get(slot)
            if not isinstance(window, dict):
                continue
            used = percent(window.get("usedPercent"))
            windows.append({
                "label": bucket.get("limitName") or key,
                "used_percent": used,
                "remaining_percent": None if used is None else max(0, min(100, 100 - used)),
                "window_minutes": window.get("windowDurationMins"),
                "resets_at": iso_reset(window.get("resetsAt")),
            })
    return [{
        "id": "codex:" + str(quota.get("accountId") or identity["email"]),
        "service": "Codex", "account": identity["email"], "label": "Текущий аккаунт Codex",
        "plan": identity.get("planType") or "", "source": "codex-local", "observed_at": utc_now(),
        "error_code": None, "windows": windows,
    }]


def collect_codex():
    return normalize_codex(read_account())


def collect_go():
    from go_probe import collect_go as source
    return source()


def collect_xiaomi(session_path=None):
    from xiaomi_probe import collect_xiaomi as source
    return source(session_path=session_path)


_SERVICE = {
    "codex-local": ("Codex", "Текущий аккаунт Codex"),
    "opencode-go": ("OpenCode Go", "OpenCode Go"),
    "xiaomi-console": ("Xiaomi MiMo", "Xiaomi MiMo Token Plan"),
}


class QuotaEngine:
    """One source collector runs at a time and observes its own cooldown."""

    def __init__(self, path, collectors=None, interval=300, min_refresh=15):
        self.path = Path(path)
        self.interval = interval
        self.min_refresh = min_refresh
        self.collectors = collectors if collectors is not None else {
            "codex-local": collect_codex,
            "opencode-go": collect_go,
            "xiaomi-console": lambda: collect_xiaomi(self.path.with_name("xiaomi-session.dpapi")),
        }
        self.lock = threading.RLock()
        self.stop_event = threading.Event()
        self.done = threading.Event()
        self.done.set()
        self._inflight: set[str] = set()
        self._last_started: dict[str, float] = {}
        self._timer = None
        self.cycle = 0
        self.state = {
            "schema_version": 1, "refresh_seconds": interval, "refreshing": False,
            "attempted_at": None, "source_attempted_at": {}, "accounts": [],
        }
        try:
            saved = json.loads(self.path.read_text(encoding="utf-8"))
            if isinstance(saved, dict) and saved.get("schema_version") == 1 and isinstance(saved.get("accounts"), list):
                self.state.update(saved)
                self.state["refreshing"] = False
                self.state["refresh_seconds"] = interval
                self.state["source_attempted_at"] = saved.get("source_attempted_at", {}) if isinstance(saved.get("source_attempted_at"), dict) else {}
        except (OSError, ValueError, UnicodeError):
            pass

    def _source_accounts(self, source):
        return sorted(row["id"] for row in self.state["accounts"] if isinstance(row, dict) and row.get("source") == source and isinstance(row.get("id"), str))

    def snapshot(self):
        with self.lock:
            result = copy.deepcopy(self.state)
            result["refreshing"] = bool(self._inflight)
            result["refreshing_accounts"] = sorted({identity for source in self._inflight for identity in self._source_accounts(source)})
            result["source_accounts"] = {source: self._source_accounts(source) for source in self.collectors}
            result["source_sharing"] = {source: identities for source, identities in result["source_accounts"].items() if len(identities) > 1}
            return result

    def refresh(self, account_id=None):
        with self.lock:
            if account_id is None:
                sources = list(self.collectors)
            else:
                if not isinstance(account_id, str) or not account_id:
                    raise ValueError("invalid_account_id")
                row = next((item for item in self.state["accounts"] if isinstance(item, dict) and item.get("id") == account_id), None)
                if row is None or row.get("source") not in self.collectors:
                    raise KeyError("unknown_account")
                sources = [row["source"]]

            now = time.monotonic()
            deferred = 0
            started = []
            for source in sources:
                if source in self._inflight:
                    continue
                elapsed = now - self._last_started.get(source, -float("inf"))
                if elapsed < self.min_refresh:
                    deferred = max(deferred, math.ceil(self.min_refresh - elapsed))
                    continue
                self._last_started[source] = now
                self._inflight.add(source)
                self.state["source_attempted_at"][source] = utc_now()
                started.append(source)

            if started:
                self.state["attempted_at"] = utc_now()
                self.done.clear()
                self.state["refreshing"] = True
                for source in started:
                    threading.Thread(target=self._run_source, args=(source,), daemon=True, name="quota-" + source).start()
            result = self.snapshot()
            if deferred and not started:
                result["refresh_deferred_seconds"] = deferred
            elif deferred:
                result["refresh_deferred_seconds"] = deferred
            return result

    def refresh_source(self, source):
        """Schedule one known source when no account row exists yet (login flow)."""
        with self.lock:
            if source not in self.collectors:
                raise KeyError("unknown_source")
            now = time.monotonic()
            if source in self._inflight:
                return self.snapshot()
            elapsed = now - self._last_started.get(source, -float("inf"))
            if elapsed < self.min_refresh:
                result = self.snapshot()
                result["refresh_deferred_seconds"] = math.ceil(self.min_refresh - elapsed)
                return result
            self._last_started[source] = now
            self.state["source_attempted_at"][source] = utc_now()
            self.state["attempted_at"] = utc_now()
            self.done.clear()
            self.state["refreshing"] = True
            threading.Thread(target=self._run_source, args=(source,), daemon=True, name="quota-" + source).start()
            return self.snapshot()

    def _run_source(self, source):
        try:
            rows = self.collectors[source]()
            if not isinstance(rows, list) or not rows:
                raise ValueError("empty_source")
            self._merge(source, rows)
        except Exception:
            self._mark_source_unavailable(source)
        finally:
            with self.lock:
                self._inflight.discard(source)
                self.state["refreshing"] = bool(self._inflight)
                self.cycle += 1
                try:
                    self._save()
                except OSError:
                    self.state["cache_error"] = "write_failed"
                if not self._inflight:
                    self.done.set()

    def _mark_source_unavailable(self, source):
        with self.lock:
            previous = [row for row in self.state["accounts"] if row.get("source") == source]
            if not previous:
                service, label = _SERVICE.get(source, ("Сервер / Mac", "Аккаунты Сервера"))
                self.state["accounts"].append({
                    "id": source + ":unavailable", "service": service,
                    "account": "Уточняется", "label": label, "plan": "", "source": source,
                    "observed_at": None, "error_code": "unavailable", "windows": [],
                })
            else:
                for row in previous:
                    row["error_code"] = "unavailable"

    def _merge(self, source, rows):
        with self.lock:
            previous = {row["id"]: row for row in self.state["accounts"] if row.get("source") == source and isinstance(row.get("id"), str)}
            merged = []
            for incoming in rows:
                if not isinstance(incoming, dict) or not isinstance(incoming.get("id"), str) or not incoming["id"]:
                    continue
                row = copy.deepcopy(incoming)
                row["source"] = source
                old = previous.get(row["id"])

                # Remote can omit accountEmail from an error payload. Keep a unique known identity.
                parts = row["id"].split(":", 2)
                if source == "remote-ssh" and row.get("error_code") and len(parts) == 3 and parts[2] == parts[1]:
                    candidates = [value for identity, value in previous.items()
                                  if identity.startswith(f"remote:{parts[1]}:") and value.get("error_code") != "account_changed" and value.get("observed_at")]
                    if len(candidates) == 1:
                        old = candidates[0]
                        row["id"] = old["id"]

                # Xiaomi reports a sentinel until a session exists; retain a unique prior identity.
                if source == "xiaomi-console" and row.get("error_code") and row["id"] == "xiaomi:unavailable":
                    candidates = [value for value in previous.values() if value.get("error_code") != "account_changed" and value.get("observed_at")]
                    if len(candidates) == 1:
                        old = candidates[0]
                        row["id"] = old["id"]

                if row.get("error_code") and old and old.get("observed_at"):
                    retained = copy.deepcopy(old)
                    retained["error_code"] = row["error_code"]
                    merged.append(retained)
                else:
                    merged.append(row)

            if not merged:
                self._mark_source_unavailable(source)
                return
            fresh_ids = {row["id"] for row in merged}
            for identity, old in previous.items():
                if identity not in fresh_ids and old.get("observed_at"):
                    retained = copy.deepcopy(old)
                    retained["error_code"] = "account_changed"
                    merged.append(retained)
            self.state["accounts"] = [row for row in self.state["accounts"] if row.get("source") != source] + merged

    def _save(self):
        self.path.parent.mkdir(parents=True, exist_ok=True)
        persisted = {
            "schema_version": 1, "refresh_seconds": self.interval,
            "attempted_at": self.state.get("attempted_at"),
            "source_attempted_at": self.state.get("source_attempted_at", {}),
            "accounts": self.state["accounts"],
        }
        temp = self.path.with_name(self.path.name + ".tmp")
        temp.write_text(json.dumps(persisted, ensure_ascii=False, allow_nan=False), encoding="utf-8")
        os.replace(temp, self.path)

    def start(self):
        with self.lock:
            if self._timer and self._timer.is_alive():
                return
            self.stop_event.clear()

        def timer():
            self.refresh()
            while not self.stop_event.wait(self.interval):
                self.refresh()

        self._timer = threading.Thread(target=timer, daemon=True, name="quota-timer")
        self._timer.start()

    def stop(self):
        self.stop_event.set()


if __name__ == "__main__":
    engine = QuotaEngine(Path(__file__).resolve().parents[2] / "artifacts/subscriptions/quotas.json")
    engine.refresh()
    engine.done.wait(50)
    print(json.dumps(engine.snapshot(), ensure_ascii=False))
